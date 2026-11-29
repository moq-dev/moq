# [L] Fix moq-relay, moq-cli, and gateway breaking APIs and CLI flags

## Goal

`moq-relay`, `moq-cli`, and the published gateway crates (`moq-hls`, `moq-rtmp`, `moq-srt`, `moq-webrtc`, `moq-rtsp`) remove leaked private bounds and binary helpers, eliminate builder panics and silent error swallowing, and standardize gateway library shapes and CLI flags before `0.22.0`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Take all `moq-relay`, `moq-cli`, and gateway breaking API fixes in `m2` (rejected: leaving `moq-cli` flags as-is; fixing only panicking APIs and deferring renames/CLI/gateway symmetry).

Decided 2026-11-29 (maintainer, `/quest-plan` relitigation of [moq-dev/moq#9930](https://github.com/moq-dev/moq/pull/9930)):

- ✅ Keep `moq-relay::internal` (matching `[internal]` and `--internal-listen` so Rust and config stay aligned), keep `--max-delay` separate from `--delay` (signaling instant/variable-latency sinks vs fixed-delay paced sinks), and keep bare `--listen`/`--connect` on gateway subcommands (`rtmp`, `srt`, `webrtc`, `rtsp`) (supersedes those three renames in the 2026-11-28 plan; rejected: prefixing gateway flags `--<proto>-*`; keeping `#9930` as written).

Changes:

1. **`rs/moq-relay` library API cleanup:**
   - Remove the private `Incoming` trait bound from public `Connection` (`rs/moq-relay/src/connection.rs`) so external callers can name the type cleanly.
   - Remove `fetch_group` (`rs/moq-relay/src/lib.rs`, move to `moq-cli` or `moq-net`) and `handoff` (binary-only Linux supervisor calling `std::process::exit`) from `moq-relay`'s public library API.
   - Split `web::Web` (`rs/moq-relay/src/web.rs`) into a builder vs immutable `Web` so `with_listen`/`with_shutdown`/`with_quic`/`with_sessions` cannot panic via `Arc::get_mut(...).expect(...)` after `routes()`.
   - Return a typed enum from `Config::parse_and_merge` (`rs/moq-relay/src/config.rs`) instead of calling `std::process::exit(0)` on `--help`/`--version`.
   - Rename `moq_relay::auth::Token` (resolved grant, collides with `moq_auth::Token`) to `Granted` (or `Grant`), keep `pub mod internal` (`Relay::internal()` / `with_internal()`) matching `[internal]` / `--internal-listen`, and remove duplicate `Relay::addr` vs `Relay::quic_addr`.
2. **`rs/moq-cli` flag and output consistency:**
   - Keep bare `--listen`/`--connect` on `rtmp`, `srt`, `webrtc`, and `rtsp` subcommands (do not force `--rtmp-*`/`--srt-*`/`--webrtc-*`/`--rtsp-connect`).
   - Keep `--max-delay` for instant/variable-latency sinks (`fmp4`, `mp4`, `h264`, `h265`) distinct from `--delay` for fixed-delay paced sinks (`ts`, `flv`, `mkv`, `rtmp`) and `--latency` for `srt`, and remove hidden `--linger` aliases (`rs/moq-cli/src/args.rs`).
   - Change `moq auth verify` (`rs/moq-cli/src/auth.rs`) to output JSON instead of Rust `{payload:#?}` debug format (matching `js/auth`), and align `moq auth serve` plural `limits.*` / `unix://` conventions with `moq-relay`.
3. **Gateway crates (`moq-rtmp`, `moq-hls`, `moq-srt`, `moq-webrtc`, `moq-rtsp`):**
   - `moq-rtmp`: enforce TLS-or-plaintext at `Server` construction (so `accept()` cannot fail silently with `None`), propagate errors from `Publish::accept` and `Play::accept` instead of returning `Ok(())`, and tidy crate-root transport plumbing (`Conn`, `Stream`, `accept_stream`, `configure_socket`).
   - `moq-hls`: remove spurious infallible `Result` from `Server::new` and `export::Broadcaster::new`, type `export::Route::broadcast` as `moq_net::Path`, and derive `Debug` on `import::Config`.
   - `moq-webrtc`: make `Error` implement `Clone` (`Arc<std::io::Error>` matching sibling gateways), fix the false `axum` re-export doc in `rs/moq-webrtc/src/lib.rs`, and align `client::Config` / `Client::pull` ergonomics (coordinating with [webrtc-dial-policy](/quest/m3/webrtc-dial-policy.md)).
   - `moq-srt`: change `Server::bind` to take a `#[non_exhaustive]` `Config` struct instead of positional `latency`, encapsulate `Client`'s public fields (`addr`, `resource`, `latency`), and validate `resource` at construction.
   - `moq-rtsp`: add `#[non_exhaustive]` `Config` (timeouts) and `Debug` on `Client`.
   - Decide and apply one consistent policy for third-party types (`axum`, `url`, `reqwest`, `rustls`) referenced in gateway public signatures (re-export where part of the contract, wrap otherwise).

Public API: breaking in `moq-relay`, `moq-cli`, `moq-rtmp`, `moq-hls`, `moq-srt`, `moq-webrtc`, and `moq-rtsp`. Wire: none.

## Related

- [moq-webrtc and moq-rtmp dial through a caller's policy](/quest/m3/webrtc-dial-policy.md) - adds `policy` to `moq_webrtc::client::Config` and `moq_rtmp::Connect`
- [Upgrade moq_hls::Server with metadata indexing, idle eviction, scoping hooks, cold-edge lookup, and transmux coalescing](/quest/m3/hls-server-lifecycle.md) - additive `moq_hls::Server` hooks
