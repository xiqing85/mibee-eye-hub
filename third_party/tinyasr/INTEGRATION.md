# Integrating tinyasr into your app

[tinyasr](https://github.com/dkaraush/tinyasr) is a Rust library with a C API, built as a static library. The models are not inside it: your app downloads the ones it needs.

1. [Build the tinyasr library](#1-build-the-tinyasr-library)
2. [Get the models](#2-get-the-models)
3. [Show the languages](#3-show-the-languages)
4. [Choose the language to recognize](#4-choose-the-language-to-recognize)
5. [Recognize](#5-recognize)

## 1. Build the tinyasr library

Get the source code from GitHub: **https://github.com/dkaraush/tinyasr**. It's written in Rust, so you need [Rust](https://rustup.rs) installed. Then build it:

```bash
git clone https://github.com/dkaraush/tinyasr.git
cd tinyasr
cargo build --release --features c-api --target aarch64-linux-android
```

Use the Rust target of each platform you ship (`aarch64-apple-ios`, `armv7-linux-androideabi`, …; add it with `rustup target add`). Link `target/<target>/release/libtinyasr.a` and include [`tinyasr.h`](https://github.com/dkaraush/tinyasr/blob/main/include/tinyasr.h) and [`tinylid.h`](https://github.com/dkaraush/tinyasr/blob/main/include/tinylid.h). On Android, call it through a small JNI bridge. For the browser, see [`web/`](https://github.com/dkaraush/tinyasr/tree/main/web).

## 2. Get the models

The list of all downloadable files is at:

**https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models.json**

```json
{ "languages": ["hi", "hi-Deva", "mr", "mr-Deva", "ur"], "model": "https://…/hi-mr-ur.tzf.gz", "version": 10 }
```

You need:

| File | For |
|---|---|
| a speech model (~30–38 MiB) | the languages it lists |
| `silero-vad` (~2 MiB) | always: finds the speech |
| `tinylid` (~4 MiB) | auto-detecting the language |
| `tinypar` (~0.7 MiB) | splitting long text into paragraphs (optional) |

- `languages`: the codes this file is offered for, default variant first. `tinylid`, `tinypar` and `silero-vad` are not languages but the helper models.
- `model`: direct link, gzipped. Unpack it before loading.
- `version`: **the lowest `tinyasr_version()` allowed to use this file.**

### The version rule

> For **each code**, use the entry with the highest `version` that is **≤ `tinyasr_version()`**. Ignore newer entries completely: don't show, download or load them.

Resolve per code, not per file, because a new version may regroup languages:

```python
def resolve(entries, lib_version):        # lib_version = tinyasr_version()
    best = {}                             # code -> entry, in file order
    for e in entries:
        if e["version"] > lib_version:
            continue
        for code in e["languages"]:
            if code not in best or e["version"] > best[code]["version"]:
                best[code] = e            # same version: the first entry wins
    return best
```

Example: `en, ru, uk` is at 10, and a new `uk` model is added at 11.

| App's library | `en`, `ru` | `uk` |
|---|---|---|
| 10 | v10 file | v10 file |
| 11 | v10 file | v11 file |

The helper models follow the same rule. Compare codes ignoring case, with `_` equal to `-` (the library reports `sr_latn` for `sr-Latn`).

### Downloading and updating

- Cache the whole `models.json` and run `resolve()` on every launch, so a library update takes effect without a new fetch. Refetch about once a day and after an app update.
- Save `model` (the link) and `version` with each unpacked file. A different link from `resolve()` means an update: keep using the old file until the new one is ready, then swap. Update in the background on Wi-Fi only.
- Before loading, check that the saved `version` ≤ `tinyasr_version()`, in case the app was downgraded.
- Unpack to a temporary file, then rename. If `tinyasr_load` returns an error, delete the file and download it again.
- Delete a file once no code resolves to it.

## 3. Show the languages

Build the list from `resolve()`, never from the raw file:

1. **One row per base language**, the part before the first `-` or `_`: `uz-Latn`, `uz-Cyrl` → one "Uzbek" row. Skip the helpers.
2. **Order:** the user's own languages first (account country, app, system, keyboard), then file order.
3. **Name:** localized by the system in the app's language, e.g. `Locale.getDisplayLanguage`.
4. **Variants:** if a base has several codes, show the current one in the name, "Uzbek (Latin)", and open a menu of the others. Save the choice per base language. Default: the first code.
5. **Variant label:** your own translation if there is one; else the system's name for a script (`Cyrl`) or region (`EG`); else the suffix itself (`Sorani`, `Gulf`, `Bokmål`). `uz-Latin-Russian` needs your own: "Latin, Russian".
6. **Flag** (optional): the variant's region (`ar-EG` → Egypt), else the language's main country.
7. **Download state and size belong to the file, not the row:** downloading `ru` also brings `en` and `uk`.

If `resolve()` has no speech models, hide the speech features.

## 4. Choose the language to recognize

tinyasr takes **exactly one code** per recognition. If the user picked a language, pass its saved variant, e.g. `uz-Cyrl`, and load `best[code]`. Otherwise auto-detect with tinylid, as below.

### Limit the candidates

Don't detect among all the languages: the fewer the candidates, the fewer the mistakes. Collect the languages the user is likely to speak, most likely first, without repeats:

1. languages of the enabled keyboards, the current one first
2. app language
3. system languages
4. main language of the account's country
5. languages the user downloaded by hand

Keep only those in `resolve()`. Don't add a language just because it shares a file with another: a user with English and Russian keyboards shouldn't get Ukrainian because of `en-ru-uk`. If only one is left, skip detection.

This list is for the user's own speech. For someone else's (voice messages, calls) the user's keyboards say little: use the chat's languages if you know them, else all the downloaded ones.

### Detect

Call `tinylid_detect` with one code per base language as `candidates` (the saved variant or the default). It returns one of them, so `best[code]` is the file to load. For Kurdish pass plain `ku`: tinylid hears the difference and returns `ku-Sorani` or `ku-Kurmanji`. It can't hear scripts or spellings, so those always come from the user's choice.

### Don't trust the first seconds

Detection from the first few seconds **is not accurate**, and tinylid always names a candidate, even when it's unsure. So:

- **Save the language of the last dictation** and start with it as the fallback. The first time, use the first candidate.
- Switch only when tinylid is sure enough. The less speech it heard, the surer it must be. The web demo uses:

  | Speech heard | 1 s | 2 s | 5 s and more |
  |---|---|---|---|
  | Minimum probability | 0.85 | 0.75 | 0.6 |

- Check again at 1, 2, 5, 10 and 20 s of speech: later answers are better and may correct an earlier one. After a switch, recognize the audio again from the start in the new language.
- If it's still unsure when the recording ends, take its best guess only from 0.4 up (also from the web demo). Below that, or with no speech, keep the fallback.
- Save the final language as the next fallback only if tinylid was sure or the user picked it. Otherwise one wrong guess carries over to the next dictation.
- Show the language in use and let the user change it with one tap.

## 5. Recognize

Audio is always **mono, 16 kHz, float in [-1, 1]**. Convert it first. The calls block, so run them on a background thread.

### Load

```c
char err[512];
tinyasr_models *m = tinyasr_load_file("en-ru-uk.tzf", "silero_vad.onnx", err, sizeof err);  // unpacked files
if (!m) { fprintf(stderr, "%s\n", err); return 1; }
tinyasr_set_para_file(m, "tinypar.tpar", err, sizeof err);  // optional
tinyasr_set_threads(m, 4);                                  // the number of fast CPU cores
```

Keep the model loaded between recognitions; it takes around 120 MiB of RAM. Free it with `tinyasr_free` when it isn't needed. `tinyasr.h` explains how to count the fast cores on Android and Apple devices.

### Live dictation

```c
tinyasr_session *s = tinyasr_session_new(m, "en", NULL, 0, 0, err, sizeof err);  // NULL: see err
while (recording) {
    size_t n = read_microphone(pcm);                        // your code
    handle_events(tinyasr_session_push(s, pcm, n));
}
handle_events(tinyasr_session_finish(s));
tinyasr_session_free(s);
```

`push` and `finish` return a JSON array of events, valid until the next call:

| Event | What to do |
|---|---|
| `commit` | append `words`: they are final |
| `partial` | show `open` + `tail` after the final words, replacing the previous partial |
| `replace` | replace all the text with `words` (at the end, with `tinypar`) |
| `eou` | `p` > 0.5: the sentence ended; otherwise the speaker is likely to go on |

Each word is `{"text", "start", "end"}`, with times in seconds. Put a space between words unless a word has `"join": true`.

To change the language, start a new session and push the audio recorded so far again.

### Recordings and voice messages

```c
tinyasr_file *f = tinyasr_file_new(m, "en", 0, err, sizeof err);  // NULL: see err
const char *words;
size_t n;
while ((n = read_audio(pcm)) > 0) {                         // your code: any chunk size
    tinyasr_file_push(f, pcm, n);
    while ((words = tinyasr_file_next(f))) handle_words(words);
}
tinyasr_file_finish(f);
while ((words = tinyasr_file_next(f))) handle_words(words);
tinyasr_file_free(f);
```

This is more accurate than the live text. `tinyasr_file_progress` gives the progress, from 0 to 1.

### Detect the language

```c
TinylidModel *lid = tinylid_load(lid_bytes, lid_len);       // unpacked tinylid.bin
tinylid_set_vad(lid, vad_bytes, vad_len);                   // recommended: hears only the speech
char lang[32];
float p;
if (tinylid_detect(lid, pcm, n, "en,ru,uz-Cyrl", lang, sizeof lang, &p) != 1)
    strcpy(lang, fallback);                                 // no speech
```

### Names and rare words

Chat titles and captions help recognize names. Set them before pushing audio, with `tinyasr_session_set_context` or `tinyasr_file_set_context`.
