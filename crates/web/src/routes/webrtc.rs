//! WebRTC WHIP/WHEP signalling endpoints.
//!
//! WHEP (WebRTC-HTTP Egress Protocol) lets a browser *pull* a camera stream
//! via RTCPeerConnection for sub-second latency. WHIP does the same for
//! ingest. Both exchange SDP offers/answers over plain HTTP — no WebSocket
//! signalling server needed.
//!
//! # Status
//!
//! WHEP is implemented in [`crate::webrtc_whep`] on top of `str0m`
//! (ICE/DTLS/SRTP/BWE and the H.264 payloader). The route answers an SDP
//! offer and drives the session in a background task. WHIP ingest is
//! deliberately not implemented (501): the local-camera product never acts
//! as a WebRTC ingest endpoint.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::extract::{Extension, Path};
use axum::http::header;
use axum::response::IntoResponse;
use tracing::debug;

use crate::errors::ApiError;
use crate::stream_manager::StreamManager;
use crate::webrtc_whep::WhepSession;
use security::middleware::AuthenticatedUser;

/// POST /api/webrtc/whep/{camera_id} — WHEP egress (browser pulls a stream).
///
/// Accepts an SDP offer (`Content-Type: application/sdp`) and returns an SDP
/// answer. The browser then opens RTCPeerConnection and receives H.264 video
/// over SRTP at sub-second latency.
///
/// Returns 501 until the str0m RTP bridge is implemented (see module docs).
#[tracing::instrument(skip_all)]
pub async fn whep(
    Extension(stream_manager): Extension<std::sync::Arc<StreamManager>>,
    Extension(advertised_host): Extension<Arc<String>>,
    Extension(_user): Extension<AuthenticatedUser>,
    Path(camera_id): Path<String>,
    body: String,
) -> axum::response::Response {
    // Confirm the camera has an active stream — WHEP can only egress what's
    // already being captured/encoded.
    if !stream_manager.has_stream(&camera_id).await {
        return ApiError::conflict("stream not active — start the camera first").into_response();
    }
    let Some(frames) = stream_manager.subscribe_frames(&camera_id).await else {
        return ApiError::conflict("stream has no frame broadcast").into_response();
    };
    let sps_pps = stream_manager.sps_pps(&camera_id).await;
    let host = advertised_ip(&advertised_host).await;

    debug!(camera_id = %camera_id, offer_len = body.len(), %host, "WHEP SDP offer received");

    match WhepSession::accept(&body, host, frames, camera_id.clone(), sps_pps).await {
        Ok((session, answer)) => {
            tokio::spawn(session.run());
            ([(header::CONTENT_TYPE, "application/sdp")], answer).into_response()
        }
        Err(e) => ApiError::bad_request(format!("WHEP negotiation failed: {e}")).into_response(),
    }
}

/// Resolve the host the hub advertises into the ICE address to bind.
///
/// Falls back to loopback when the advertised host is "localhost" or cannot
/// be resolved (same-machine browsers and tests). Unspecified addresses
/// (0.0.0.0) never yield a usable candidate.
async fn advertised_ip(host: &str) -> IpAddr {
    let usable = |ip: IpAddr| ip.is_ipv4() && !ip.is_unspecified();
    match host.parse::<IpAddr>() {
        Ok(ip) if usable(ip) => ip,
        _ => match tokio::net::lookup_host((host, 0)).await {
            Ok(addrs) => addrs
                .map(|a| a.ip())
                .find(|ip| usable(*ip))
                .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            Err(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        },
    }
}

/// POST /api/webrtc/whip/{camera_id} — WHIP ingest (browser pushes a stream).
///
/// Reserved for future camera-ingest use (e.g. a remote browser acting as a
/// camera source). The local-USB-camera product never needs WHIP, but the
/// endpoint is registered for protocol completeness. Returns 501.
#[tracing::instrument(skip_all)]
pub async fn whip(
    Extension(_user): Extension<AuthenticatedUser>,
    Path(_camera_id): Path<String>,
    _body: String,
) -> axum::response::Response {
    ApiError::not_implemented("WHIP ingest is not implemented").into_response()
}

// Allow unused `StatusCode` import on configurations where it's not directly
// referenced after the scaffold compiles.
#[allow(unused_imports)]
use axum::http::StatusCode as _StatusCode;
