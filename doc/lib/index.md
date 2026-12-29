---
title: Libraries
description: MoQ libraries for Rust, TypeScript, Swift, Kotlin, Python, Go, C++, and C
---

# Libraries

Two primary implementations (Rust and TypeScript) plus six native bindings wrapping the Rust core, all speaking the same wire protocol. A publisher in Python streams directly to a browser or Swift app.

| Language | Package | Best for |
| --- | --- | --- |
| <img class="language-icon" src="/icons/languages/rust.svg" alt="" /> [Rust](/lib/rs/) | `moq-net`, `hang`, and friends on crates.io | Servers, CLIs, native apps, hardware codecs, custom gateways. |
| <img class="language-icon" src="/icons/languages/typescript.svg" alt="" /> [TypeScript](/lib/js/) | `@moq/*` on npm | Browsers (WebTransport + WebCodecs) and Node/Bun/Deno. |
| <img class="language-icon" src="/icons/languages/python.svg" alt="" /> [Python](/lib/py/) | `moq-rs` on PyPI | Scripts, ML pipelines, voice/video AI agents. |
| [C++](/lib/cpp/) | `moq-cpp` via CMake or pkg-config | C++17/20 apps, game engines, plugins (no exceptions/RTTI required). |
| <img class="language-icon" src="/icons/languages/c.svg" alt="" /> [C](/lib/c/) | `moq-c` (`c/moq`) and `libmoq` (0.22 maintenance) | Plain-C API for C and other FFIs (C++ should use `moq-cpp`). |
| <img class="language-icon" src="/icons/languages/swift.svg" alt="" /> [Swift](/lib/swift/) | `Moq` via SwiftPM | iOS 16+, iPadOS, macOS 12.3+ (maintenance-only: bug fixes and compile compatibility). |
| <img class="language-icon" src="/icons/languages/kotlin.svg" alt="" /> [Kotlin](/lib/kt/) | `dev.moq:moq` on maven.moq.dev | Android 8.0+ and desktop JVM (maintenance-only: bug fixes and compile compatibility). |
| <img class="language-icon" src="/icons/languages/go.svg" alt="" /> [Go](/lib/go/) | `moq.dev/moq` | Go services and tooling (maintenance-only: bug fixes and compile compatibility). |

## Choose the layer

Use the highest layer that fits your use case:

| You need | Start with |
| --- | --- |
| Browser player or camera publisher | [`@moq/watch`](/lib/js/watch) and [`@moq/publish`](/lib/js/publish) (web components or headless API) |
| Multi-party rooms and chat | [`@moq/room`](/lib/js/room) |
| Native capture, codecs, or playback | [`moq-video`](/lib/rs/moq-video), [`moq-audio`](/lib/rs/moq-audio), [`moq-watch`](https://docs.rs/moq-watch), or your binding's `video`/`audio` layer |
| Container import/export (fMP4, TS, MP4, FLV, MKV) | [`moq-mux`](/lib/rs/moq-mux) or [`moq-cli`](/bin/cli) |
| JSON state snapshots, logs, or windows | [`@moq/json`](/lib/js/json), [`moq-json`](/lib/rs/moq-json), or your binding's [JSON layer](/lib/layers#json) |
| Custom binary tracks or pub/sub | [`@moq/net`](/lib/js/net), [`moq-net`](/lib/rs/moq-net), or your binding's root `net` layer |

See [Examples](/setup/examples) for runnable code and [Layers](/lib/layers) for how modules map across bindings.

## What every binding can do

Python, C++, generated C (`moq-c`), Swift, Kotlin, and Go wrap the same Rust core (`moq-ffi` via UniFFI), while `libmoq` exposes the older hand-written C ABI. Python, C++, and generated `moq-c` are actively developed alongside Rust and TypeScript; Go, Swift, Kotlin, and `libmoq` are maintenance-only (bug fixes and compile compatibility). Active bindings share one feature set and behavior:

- **Connect or serve**: dial relays with TLS/mTLS options and JWT tokens (`tokens` array rather than `?jwt=` in the URL), or accept incoming sessions with path-based admission.
- **Automatic reconnect**: fails fast if the very first dial is refused (e.g., bad URL or auth) unless the relay is out of capacity (`TOO_MANY_REQUESTS`), then reconnects with backoff after any established session drops. In a browser, `@moq/net` also tries a failed first dial once more each time the page comes back online or into view, or when you call `Connection.retry()`.
- **Discovery & on-demand routing**: list broadcasts by prefix (`announced`), follow publisher restarts (`follow`), request one stream (`request`), announce routes (`route`), or serve paths lazily (`claim`).
- **Media & codecs**: publish/subscribe encoded media (catalog populated automatically from bitstreams), import container streams (`fmp4`, etc.), or pass raw pixels/PCM to built-in hardware codecs (VideoToolbox, Media Foundation, MediaCodec, NVENC/NVDEC, VAAPI, V4L2) with software H.264 fallback (OpenH264 encode, kodecs-h264 decode).
- **Adaptive bitrate & simulcast**: track send-rate estimates, chain simulcast video rungs via `lower`, and divide receive-rate estimates across watched broadcasts via `viewers()`.
- **Raw tracks, datagrams, and JSON**: stream tracks with per-subscriber priority/delay, unreliable datagram tracks, per-group DEFLATE compression, group fetch by start, and JSON snapshots/streams/windows.
- **In-band auth & renewal (`moq-lite-07`)**: watch the relay's approved grant (`grants()`) and renew/swap tokens on a live session without reconnecting (`tokens()` / `credential()`).
- **Clean lifecycle**:
  - **Ending a broadcast**: finish each track and the catalog (`finish()`) to signal clean end of content; keep the broadcast open only as long as late subscribers need to drain, then close it.
  - **Media reads**: consumers yield frames, gaps (lost media), and encoder ends (not EOF); drop/close decoded video frames promptly so hardware decoder pools do not stall.
  - **Audio grouping & breaks**: video groups on keyframes, audio groups every ~100 ms (`cut()` ends early); call `discontinuity()` on seeks or pauses.
  - **Disabled renditions**: skip renditions with `enabled: false` and prefer higher `preference` values (`0` default, `-1` fallback transcode).
  - **Relaying**: enable `proxy` on an `OriginProducer` only when forwarding broadcasts between sessions.
  - **Errors**: inspect each package's structured helper, such as `moq_net::Error::retry()`, `moq_tokio::Error::is_auth()`, or `Moq.Errors.retry(err)`, instead of matching error text.

See [Upgrade](/setup/upgrade#migration-guides) for per-package migration guides.
