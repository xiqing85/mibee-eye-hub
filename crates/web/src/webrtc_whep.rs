//! WHEP (WebRTC-HTTP Egress Protocol) egress for hub camera streams.
//!
//! The browser POSTs an SDP offer; we answer with an SDP answer whose ICE
//! candidate is this host's UDP port, then drive a sans-IO [`str0m::Rtc`]
//! session: ICE/DTLS/SRTP/BWE are str0m's, the H.264 payloader is str0m's,
//! and this module only feeds it access units from the camera's frame
//! broadcast. WHIP ingest is intentionally not implemented (the local-camera
//! product never needs it).

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use streaming::source::MediaFrame;

/// A completed access unit ready for the RTP payloader.
#[derive(Debug, PartialEq, Eq)]
pub struct CompletedAu {
    /// RTP timestamp in milliseconds (the camera's frame timestamp).
    pub timestamp_ms: u64,
    /// Whether the AU contains a keyframe.
    pub keyframe: bool,
    /// Annex-B framed access unit.
    pub data: Vec<u8>,
}

/// Groups per-NAL video frames into access units by timestamp.
///
/// The hub's frame broadcast carries one NAL unit per `MediaFrame`; str0m's
/// frame-level writer expects a complete AU. Frames with the same timestamp
/// are concatenated with Annex-B start codes and flushed when the timestamp
/// changes. Nothing is emitted before the first keyframe, so a late WHEP
/// viewer never receives a mid-GOP stream it cannot decode.
#[derive(Debug, Default)]
pub struct AuAssembler {
    pending: Vec<u8>,
    timestamp_ms: Option<u64>,
    keyframe: bool,
    waiting_keyframe: bool,
}

impl AuAssembler {
    /// A fresh assembler that waits for a keyframe.
    pub fn new() -> Self {
        Self {
            waiting_keyframe: true,
            ..Self::default()
        }
    }

    /// Re-enter keyframe-waiting (e.g. after a PLI or a reconnect).
    pub fn request_keyframe(&mut self) {
        self.waiting_keyframe = true;
        self.pending.clear();
        self.timestamp_ms = None;
        self.keyframe = false;
    }

    /// Feed one NAL unit. Returns the previous AU when this NAL starts a new
    /// timestamp, or the current AU when `flush` is set.
    pub fn push(
        &mut self,
        nalu: &[u8],
        timestamp_ms: u64,
        keyframe: bool,
        sps_pps: Option<&(Vec<u8>, Vec<u8>)>,
    ) -> Option<CompletedAu> {
        if nalu.is_empty() {
            return None;
        }
        if self.waiting_keyframe {
            if !keyframe {
                return None;
            }
            self.waiting_keyframe = false;
        }
        let mut done = None;
        if self.timestamp_ms.is_some_and(|ts| ts != timestamp_ms) {
            done = self.take();
        }
        if self.timestamp_ms.is_none() {
            self.timestamp_ms = Some(timestamp_ms);
            if keyframe && let Some((sps, pps)) = sps_pps {
                Self::append(&mut self.pending, sps);
                Self::append(&mut self.pending, pps);
            }
        }
        self.keyframe |= keyframe;
        Self::append(&mut self.pending, nalu);
        done
    }

    /// Flush the in-progress AU (end of session / stream pause).
    pub fn flush(&mut self) -> Option<CompletedAu> {
        self.take()
    }

    fn take(&mut self) -> Option<CompletedAu> {
        let timestamp_ms = self.timestamp_ms.take()?;
        let data = std::mem::take(&mut self.pending);
        let keyframe = std::mem::take(&mut self.keyframe);
        if data.is_empty() {
            return None;
        }
        Some(CompletedAu {
            timestamp_ms,
            keyframe,
            data,
        })
    }

    fn append(dst: &mut Vec<u8>, nalu: &[u8]) {
        dst.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        dst.extend_from_slice(nalu);
    }
}

/// One WHEP viewer session.
pub struct WhepSession {
    rtc: Rtc,
    mid: Mid,
    socket: UdpSocket,
    frames: broadcast::Receiver<Arc<MediaFrame>>,
    camera_id: String,
    assembler: AuAssembler,
    sps_pps: Option<(Vec<u8>, Vec<u8>)>,
    connected: bool,
    finished: bool,
    last_push: Option<Instant>,
}

impl WhepSession {
    /// Accept an SDP offer, bind the media socket and return the session
    /// plus the SDP answer to send back.
    pub async fn accept(
        offer: &str,
        host: IpAddr,
        frames: broadcast::Receiver<Arc<MediaFrame>>,
        camera_id: String,
        sps_pps: Option<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(Self, String)> {
        if !host.is_ipv4() || host.is_unspecified() {
            return Err(anyhow!("WHEP: {host} is not a usable IPv4 ICE address"));
        }
        // Bind the exact address we advertise: the ICE agent matches incoming
        // STUN requests by destination address, so a wildcard socket would
        // silently discard every check.
        let socket = UdpSocket::bind(SocketAddr::new(host, 0))
            .await
            .with_context(|| format!("WHEP: bind media socket on {host}"))?;
        let port = socket.local_addr()?.port();

        let mut rtc = Rtc::new(Instant::now());
        // We are the ICE responder behind a browser that initiates checks.
        rtc.direct_api().set_ice_lite(true);
        let candidate = Candidate::host(SocketAddr::new(host, port), "udp")?;
        if rtc.add_local_candidate(candidate).is_none() {
            return Err(anyhow!("WHEP: ICE rejected the local candidate"));
        }

        let offer = SdpOffer::from_sdp_string(offer).context("WHEP: parse SDP offer")?;
        let answer = rtc.sdp_api().accept_offer(offer)?;
        let answer_sdp = answer.to_sdp_string();
        let mid =
            video_mid(&answer_sdp).ok_or_else(|| anyhow!("WHEP: offer has no video m-line"))?;

        info!(%camera_id, port, mid = %mid, "WHEP session accepted");
        Ok((
            Self {
                rtc,
                mid,
                socket,
                frames,
                camera_id,
                assembler: AuAssembler::new(),
                sps_pps,
                connected: false,
                finished: false,
                last_push: None,
            },
            answer_sdp,
        ))
    }

    /// Drive the session until the peer disconnects or the stream ends.
    pub async fn run(mut self) {
        let mut buf = vec![0u8; 65536];
        while !self.finished {
            let timeout = loop {
                match self.rtc.poll_output() {
                    Ok(Output::Timeout(t)) => break t,
                    Ok(Output::Transmit(t)) => {
                        if let Err(e) = self.socket.send_to(&t.contents, t.destination).await {
                            debug!(error = %e, "WHEP: UDP send failed");
                        }
                    }
                    Ok(Output::Event(ev)) => self.on_event(ev),
                    Err(e) => {
                        warn!(%self.camera_id, error = %e, "WHEP: RTC error");
                        return;
                    }
                }
            };
            let sleep = timeout.saturating_duration_since(Instant::now());
            tokio::select! {
                biased;
                frame = self.frames.recv() => match frame {
                    Ok(frame) => self.on_frame(&frame),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        debug!(%self.camera_id, skipped = n, "WHEP: frames lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                res = self.socket.recv_from(&mut buf) => {
                    if let Ok((n, source)) = res {
                        let destination = self
                            .socket
                            .local_addr()
                            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
                        if let Ok(contents) = (&buf[..n]).try_into() {
                            let input = Input::Receive(
                                Instant::now(),
                                Receive {
                                    proto: Protocol::Udp,
                                    source,
                                    destination,
                                    contents,
                                },
                            );
                            if let Err(e) = self.rtc.handle_input(input) {
                                debug!(error = %e, "WHEP: handle_input failed");
                            }
                        }
                    }
                },
                _ = tokio::time::sleep(sleep) => {
                    // Flush an AU whose timestamp stopped advancing (end of a
                    // burst) so the last frame is not held until the next one.
                    if self
                        .last_push
                        .is_some_and(|t| t.elapsed() > Duration::from_millis(200))
                        && let Some(au) = self.assembler.flush()
                    {
                        self.write_au(au);
                        self.last_push = None;
                    }
                    if let Err(e) = self.rtc.handle_input(Input::Timeout(Instant::now())) {
                        debug!(error = %e, "WHEP: timeout input failed");
                    }
                }
            }
        }
        info!(%self.camera_id, "WHEP session ended");
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::Connected => {
                self.connected = true;
                self.assembler.request_keyframe();
                info!(%self.camera_id, "WHEP connected");
            }
            Event::IceConnectionStateChange(state) => {
                debug!(%self.camera_id, ?state, "WHEP ICE state");
                if matches!(state, IceConnectionState::Disconnected) {
                    self.connected = false;
                    self.finished = true;
                }
            }
            Event::KeyframeRequest(req) => {
                debug!(%self.camera_id, ?req, "WHEP keyframe requested (PLI/FIR)");
                // The hub broadcast is one-way; the camera's periodic IDR
                // recovers the viewer. A future upstream keyframe-request
                // hook would go here.
                self.assembler.request_keyframe();
            }
            Event::EgressBitrateEstimate(bwe) => {
                debug!(%self.camera_id, ?bwe, "WHEP bandwidth estimate");
            }
            Event::Closed => {
                self.connected = false;
                self.finished = true;
            }
            _ => {}
        }
    }

    fn on_frame(&mut self, frame: &MediaFrame) {
        if !self.connected {
            return;
        }
        let MediaFrame::Video {
            data,
            timestamp,
            keyframe,
        } = frame
        else {
            return;
        };
        if let Some(au) = self
            .assembler
            .push(data, *timestamp, *keyframe, self.sps_pps.as_ref())
        {
            self.write_au(au);
        }
    }

    fn write_au(&mut self, au: CompletedAu) {
        let Some(writer) = self.rtc.writer(self.mid) else {
            return;
        };
        let Some(pt) = writer
            .payload_params()
            .find(|p| p.spec().codec == Codec::H264)
            .map(|p| p.pt())
        else {
            debug!(%self.camera_id, "WHEP: no negotiated H264 payload type");
            return;
        };
        let rtp_time = MediaTime::new(au.timestamp_ms.saturating_mul(90), Frequency::NINETY_KHZ);
        if let Err(e) = writer.write(pt, Instant::now(), rtp_time, au.data) {
            debug!(%self.camera_id, error = %e, keyframe = au.keyframe, "WHEP: write failed");
        }
    }
}

/// Extract the `a=mid` of the first `m=video` section from an SDP string.
///
/// str0m's SDP media-line type is not publicly nameable, so the answer text
/// is the smallest stable surface to read the mid from.
fn video_mid(sdp: &str) -> Option<Mid> {
    let mut in_video = false;
    for line in sdp.lines() {
        if line.starts_with("m=") {
            in_video = line.starts_with("m=video");
        } else if in_video && let Some(mid) = line.strip_prefix("a=mid:") {
            return Some(Mid::from(mid.trim()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use str0m::media::{Direction, MediaKind};

    fn client_offer() -> String {
        let mut client = Rtc::new(Instant::now());
        let candidate = Candidate::host("127.0.0.1:5001".parse().unwrap(), "udp").unwrap();
        client.add_local_candidate(candidate).unwrap();
        let mut change = client.sdp_api();
        change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, _pending) = change.apply().unwrap();
        offer.to_sdp_string()
    }

    #[tokio::test]
    async fn accepts_offer_and_answers_h264_with_a_candidate() {
        let (tx, rx) = broadcast::channel(4);
        drop(tx);
        let (session, answer) = WhepSession::accept(
            &client_offer(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            rx,
            "cam-test".into(),
            None,
        )
        .await
        .unwrap();
        assert!(answer.contains("m=video"), "{answer}");
        assert!(answer.contains("H264"), "{answer}");
        assert!(answer.contains("a=ice-ufrag"), "{answer}");
        assert!(answer.contains("a=fingerprint"), "{answer}");
        assert!(answer.contains("a=candidate"), "{answer}");
        assert_eq!(session.mid, video_mid(&answer).unwrap());
    }

    #[tokio::test]
    async fn whep_loopback_delivers_a_keyframe() {
        use str0m::change::SdpAnswer;
        use tokio::net::UdpSocket;

        let (tx, rx) = broadcast::channel(16);
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_sock.local_addr().unwrap();

        let mut client = Rtc::new(Instant::now());
        let cand = Candidate::host(client_addr, "udp").unwrap();
        client.add_local_candidate(cand).unwrap();
        let mut change = client.sdp_api();
        change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = change.apply().unwrap();

        let (session, answer) = WhepSession::accept(
            &offer.to_sdp_string(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            rx,
            "cam-loopback".into(),
            None,
        )
        .await
        .unwrap();
        client
            .sdp_api()
            .accept_answer(pending, SdpAnswer::from_sdp_string(&answer).unwrap())
            .unwrap();

        let server = tokio::spawn(session.run());

        let mut connected = false;
        let mut media = Vec::new();
        let mut ts = 1000u64;
        let mut next_send = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && media.is_empty() {
            loop {
                match client.poll_output().unwrap() {
                    Output::Transmit(t) => {
                        client_sock
                            .send_to(&t.contents, t.destination)
                            .await
                            .unwrap();
                    }
                    Output::Event(ev) => match ev {
                        Event::Connected => connected = true,
                        Event::MediaData(md) => media.push(md),
                        _ => {}
                    },
                    Output::Timeout(_) => break,
                }
            }
            if connected && Instant::now() >= next_send {
                // Keep feeding keyframes until one lands after the server's
                // own Connected event; the first few can race it.
                tx.send(Arc::new(MediaFrame::Video {
                    keyframe: true,
                    data: vec![0, 0, 0, 1, 0x65, 1, 2, 3],
                    timestamp: ts,
                }))
                .unwrap();
                ts += 33;
                next_send = Instant::now() + Duration::from_millis(50);
            }
            let mut buf = [0u8; 2048];
            if let Ok(Ok((n, source))) =
                tokio::time::timeout(Duration::from_millis(10), client_sock.recv_from(&mut buf))
                    .await
            {
                let input = Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: client_addr,
                        contents: (&buf[..n]).try_into().unwrap(),
                    },
                );
                client.handle_input(input).unwrap();
            }
            client.handle_input(Input::Timeout(Instant::now())).unwrap();
        }
        server.abort();
        assert!(connected, "WHEP loopback never connected");
        assert!(!media.is_empty(), "WHEP loopback delivered no media");
        let data = media[0].data.clone();
        assert!(
            data.windows(3).any(|w| w == [0x65, 1, 2]),
            "payload missing IDR: {data:?}"
        );
    }

    #[test]
    fn video_mid_reads_the_video_section() {
        let sdp = "v=0\nm=audio 9 UDP/TLS/RTP/SAVPF 0\na=mid:0\nm=video 9 UDP/TLS/RTP/SAVPF 96\na=mid:1\n";
        assert_eq!(video_mid(sdp), Some(Mid::from("1")));
        assert_eq!(video_mid("v=0\n"), None);
    }

    fn nalu(id: u8) -> Vec<u8> {
        vec![0x65, id, id, id]
    }

    #[test]
    fn assembler_waits_for_a_keyframe() {
        let mut a = AuAssembler::new();
        assert_eq!(a.push(&nalu(1), 1000, false, None), None);
        assert_eq!(a.push(&nalu(2), 1000, false, None), None);
        assert_eq!(
            a.flush(),
            None,
            "nothing buffered before the first keyframe"
        );
    }

    #[test]
    fn assembler_batches_same_timestamp_nals_and_flushes_on_change() {
        let mut a = AuAssembler::new();
        let sps_pps = (vec![0x67, 1], vec![0x68, 2]);
        assert_eq!(a.push(&nalu(1), 1000, true, Some(&sps_pps)), None);
        assert_eq!(a.push(&nalu(2), 1000, false, Some(&sps_pps)), None);
        assert_eq!(a.push(&nalu(3), 1000, false, Some(&sps_pps)), None);

        let au = a
            .push(&nalu(4), 1033, false, Some(&sps_pps))
            .expect("first AU");
        assert_eq!(au.timestamp_ms, 1000);
        assert!(au.keyframe);
        let payload =
            sps_pps.0.len() + sps_pps.1.len() + nalu(1).len() + nalu(2).len() + nalu(3).len();
        // Five NAL units, one 4-byte start code each.
        assert_eq!(au.data.len(), payload + 5 * 4);

        let au = a
            .push(&nalu(5), 1066, false, Some(&sps_pps))
            .expect("second AU");
        assert_eq!(au.timestamp_ms, 1033);
        assert!(!au.keyframe);
    }

    #[test]
    fn request_keyframe_drops_partial_au() {
        let mut a = AuAssembler::new();
        a.push(&nalu(1), 1000, true, None);
        a.request_keyframe();
        assert_eq!(a.flush(), None);
        assert_eq!(a.push(&nalu(2), 1033, false, None), None);
        assert_eq!(
            a.push(&nalu(3), 1066, true, None),
            None,
            "AU stays open for same-timestamp NALs"
        );
        let au = a.flush().expect("keyframe AU");
        assert!(au.keyframe);
        assert_eq!(au.timestamp_ms, 1066);
    }
}
