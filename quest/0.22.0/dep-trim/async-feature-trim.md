# [M] Trim tokio full and replace futures meta-crate with direct crates

## Goal

Every workspace crate currently specifying `tokio = { features = ["full"] }` (10
crates, notably published libraries `moq-tokio`, `moq-hls`, `moq-srt`, `moq-webrtc`,
and `moq-gst`) requests only the exact Tokio features its non-test code uses, and
all 24 workspace crates depending on the `futures` meta-crate migrate to direct
`futures-util` (`default-features = false, features = ["alloc"]`) / `futures-core`
(plus `futures-channel`/`futures-sink` only where used), eliminating `futures`,
`futures-executor`, `futures-macro`, and `futures-io` from workspace crates and
downstream builds.

Non-goals: changing public APIs or runtime behavior.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit):
- ✅ Replace `tokio` `"full"` across the 10 crates with minimal per-crate feature
  lists (gating `tokio/signal` behind `moq-tokio/jemalloc` where `jemalloc.rs:49` is
  the only caller) and keep test-only Tokio features in `[dev-dependencies]`
  (rejected: leaving `"full"` on published libraries).
- ✅ Replace the `futures` meta-crate across the 24 crates with direct `futures-util`
  (`default-features = false, features = ["alloc"]`) and `futures-core` (adding
  `futures-channel`/`futures-sink` only on crates that use them, such as `qmux` and
  test suites), dropping `futures`, `futures-executor`, `futures-macro`, and
  `futures-io` completely (rejected: keeping `futures = { default-features = false,
  features = ["std"] }`, which still enables `futures-io`, `futures-channel`,
  `futures-sink`, and `memchr`).

Implementation:

1. **Trim `tokio` `"full"`** in:
   - `rs/moq-tokio/Cargo.toml:88`: drop `fs`, `process`, `io-std`, and move
     `tokio/signal` into `jemalloc = [..., "tokio/signal"]` (keep `io-util`, `macros`,
     `net`, `rt`, `rt-multi-thread`, `sync`, `time`; add test-only features under
     `[dev-dependencies]`).
   - `rs/moq-hls/Cargo.toml:49`, `rs/moq-srt/Cargo.toml:48`,
     `rs/moq-webrtc/Cargo.toml:50`, `rs/moq-gst/Cargo.toml:31`,
     `rs/moq-relay/Cargo.toml:83`, `rs/moq-cli/Cargo.toml:126`,
     `rs/moq-boy/Cargo.toml:45`, `rs/moq-bench/Cargo.toml:31`,
     `rs/moq-interop/Cargo.toml:71`, plus dev-deps in `qmux`, `moq-rtsp`, and
     `moq-transcode`: specify only the exact features required for compilation
     (verified by isolated `cargo check -p <crate> --no-default-features` / default
     features without `workspace-hack`).
2. **Replace `futures` meta-crate**:
   - Replace `futures = "0.3"` in root `Cargo.toml:100` with
     `futures-core = "0.3"`,
     `futures-util = { version = "0.3", default-features = false, features = ["alloc"] }`
     (plus `futures-channel` / `futures-sink` with `default-features = false` in
     root `[workspace.dependencies]` for crates that actually use channels/sinks).
   - Replace the 2 production `futures::join!`/`futures::try_join!` calls
     (`rs/moq-tokio/src/connection/handover.rs:24`,
     `rs/moq-tokio/src/quic/web/server.rs:33`) with `tokio::join!`/`tokio::try_join!`
     (and test-only `futures::join!` / `futures::executor::block_on` with
     `tokio::join!` / `futures_util::future::join` / `pollster::block_on`).
   - Update imports across the 24 workspace crates (`rs/moq-net`, `rs/kio`,
     `rs/qmux`, `rs/moq-tokio`, `rs/moq-relay`, `rs/moq-cli`, `rs/moq-archive`,
     `rs/moq-hls`, `rs/moq-rtmp`, `rs/moq-rtsp`, `rs/moq-srt`, `rs/moq-watch`,
     and dev-dep users) and `bench/fanout/session/Cargo.toml`.
3. Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`.
   Confirm `futures`, `futures-executor`, `futures-macro`, and `futures-io` no longer
   appear in `cargo tree -p moq-net --features async -e normal` or
   `cargo tree -p moq-tokio -e normal`.
4. Verify with `just rs features`, `just rs check`, `just api-diff`, and `just ci`.
   Check downstream workspace builds (`moq.pro` already enables `tokio/full`; note
   any missing direct `tokio` features in `studio`/`kixel.ai`/`code` as follow-up
   issues if discovered).

Public API: none. Wire: none.
