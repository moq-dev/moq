# [M] Standardize Debug, Clone, and Send+Sync bounds across published Rust crates

## Goal

Close additive trait-bound gaps across published Rust library crates in `0.22.x` (`phase = "additive"`):
1. Implement secret-redacting `fmt::Debug` on core public handle types across `moq-net`, `moq-tokio`, `moq-uring`, `moq-relay`, `moq-watch`, `moq-mux`, and `moq-hls` so downstream applications can `#[derive(Debug)]` on structs holding MoQ handles.
2. Add additive `Clone` derives on error enums whose variants are already `Clone` (starting with `moq_auth::KeyError`).
3. Add compile-time `Send + Sync + 'static + Debug + Display + std::error::Error` trait assertions for every published crate's public `Error` types (and `Send + Sync + Debug` for primary thread-safe handles) so future refactors cannot silently drop bounds.

Non-goals: changing non-`Clone` error variants that currently hold `std::io::Error` or third-party non-`Clone` errors (that breaking cleanup belongs with [Seal third-party error types](/quest/0.23/rust-hide-third-party-error-and-api-leaks.md) in `0.23`), or adding `PartialEq` to config structs (already tracked in [Narrow public crate roots](/quest/0.23/narrow-rust-crate-roots.md)).

## Plan

### Verified gaps on `main`

1. **Core public handles missing `Debug`**:
   - `moq-net`: `Client` (`rs/moq-net/src/client.rs:15`), `Server` / `Accept` / `Handshake` (`rs/moq-net/src/server.rs:27,297,651`), `Reconnect` (`rs/moq-net/src/reconnect.rs:427`), `auth::{Handle, Watch, Requests, Request, Issued}` (`rs/moq-net/src/auth.rs:667,2070,2144,2456,2927`), `goaway::Consumer` (`rs/moq-net/src/goaway.rs:28`), `stats::{Registry, Handle, Wire, Session, Changes}` (`rs/moq-net/src/stats.rs:1356,1754,1949,2068,2091`), `broadcast::{Producer, Consumer, Requests, DatagramRequests, Demand}` (`rs/moq-net/src/model/broadcast.rs:400,1092,1312,1421,1839`), `datagram::{Producer, Request, Consumer}` (`rs/moq-net/src/model/datagram.rs:367,589,675`), `bandwidth::{Producer, Demand, Weak, Reservation, Viewer, Consumer}` (`rs/moq-net/src/model/bandwidth.rs`), `follow::Following` (`rs/moq-net/src/model/follow.rs:104`).
   - `moq-relay`: `Cluster` (`rs/moq-relay/src/cluster.rs:65`), `Relay` (`rs/moq-relay/src/relay.rs:76`), `Ready` (`rs/moq-relay/src/relay.rs:33`).
   - `moq-uring`: `udp::Bound` (`rs/moq-uring/src/udp.rs:484`), `quic::driver::connection::Connecting` (`rs/moq-uring/src/quic/driver/connection.rs:216`).
   - `moq-watch`: `Player`, `Driver` (`rs/moq-watch/src/player.rs:434,679`), `audio::{Pcm, Speaker, Playhead, Utterances}` (`rs/moq-watch/src/audio.rs:64,88,402,417`), `video::{Frames, Wake}` (`rs/moq-watch/src/video/frames.rs:40,240`).
   - `moq-mux` & `moq-hls`: top-level `Producer`, `Import`, `Export`, `Demuxer`, `hls::Server`, `hls::Import` handles.
2. **Additive `Clone` omissions on error enums**:
   - Almost every published crate's `Error` implements `Clone` (`moq-net`, `moq-tokio::Error`, `hang`, `moq-archive`, `moq-audio`, `moq-hls`, `moq-json`, `moq-mux`, `moq-rtmp`, `moq-rtsp`, `moq-srt`, `moq-stats`, `moq-transcode`, `moq-video`, `moq-watch`, `moq-webrtc`, `qmux`), whereas `moq_auth::KeyError` (`rs/moq-auth/src/error.rs:21`: all variants are unit, `&'static str`, `usize`, or `String`) omits `Clone` and `PartialEq, Eq`.
3. **Missing compile-time trait-bound assertions**:
   - Most published crates lack static assertions that their public `Error` types stay `Send + Sync + 'static + Debug + Display + std::error::Error` and their public handles stay `Send + Sync + Debug` (only `kio::Lock` / `Mutex` and a few isolated tests verify this).

### Implementation steps

1. **Add `fmt::Debug` implementations to public handles**:
   - Implement `std::fmt::Debug` for the listed handles in `moq-net`, `moq-relay`, `moq-uring`, `moq-watch`, `moq-mux`, and `moq-hls` (plus audit `moq-auth` and `moq-tokio` for any remaining `Debug`-less public handles).
   - **Secret-safety rule**: any type that can hold tokens, credentials, URLs with query strings, or keys (such as `moq_net::auth::{Handle, Request}`, `moq_net::Client`, `moq_net::Reconnect`) MUST redact sensitive fields in `Debug` (printing only counts, paths, or `finish_non_exhaustive()`, matching `moq_net::setup::Token`'s `Debug` impl at `rs/moq-net/src/setup.rs:141-145`). Add unit tests asserting formatted `Debug` output never prints a test token or secret.
2. **Add additive `Clone` / `PartialEq` / `Eq` where variants already support it**:
   - Derive `Clone, PartialEq, Eq` on `moq_auth::KeyError` (`rs/moq-auth/src/error.rs:21`), and audit every other non-`Clone` error enum (`moq_tokio::connect::Error`, `moq_relay::auth::Error`, etc.) for variants that already allow an additive `Clone` derive without changing fields.
3. **Add compile-time trait-bound assertion tests**:
   - Add a `#[cfg(test)]` static-assertion helper (`fn assert_error<T: std::error::Error + Send + Sync + 'static + fmt::Debug + fmt::Display>() {}` and `fn assert_handle<T: Send + Sync + fmt::Debug>() {}`, plus `!Send` checks where thread-local by design such as `moq-uring`) across every published library crate (`moq-net`, `moq-tokio`, `moq-uring`, `moq-auth`, `moq-crypto`, `moq-relay`, `hang`, `moq-msf`, `moq-json`, `moq-stats`, `moq-mux`, `moq-archive`, `moq-audio`, `moq-video`, `moq-transcode`, `moq-watch`, `moq-rtmp`, `moq-rtsp`, `moq-srt`, `moq-webrtc`, `kio`, `kixel-net`, `kuic`, `kuic-sock`, `kongest`, `qmux`).
4. **Verify**:
   - Run `just check` and `just api-diff --deny` to confirm every change is strictly additive under `phase = "additive"`.

Public API: additive (`Debug` impls on public handles, `Clone`/`PartialEq`/`Eq` on `moq_auth::KeyError` and eligible error enums). Wire: none.

## Related

- [Seal third-party error types, From impls, and anyhow leaks behind typed crate errors](/quest/0.23/rust-hide-third-party-error-and-api-leaks.md) - `0.23` companion that unlocks `Clone` on `moq-crypto` / `moq-auth` / `moq-tokio` errors holding non-`Clone` dependency errors
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - adds `PartialEq` on pure config structs in `0.23`
