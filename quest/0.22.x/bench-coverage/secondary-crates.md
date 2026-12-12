# [S] Benchmark moq-tokio accept and failover on swole

## Goal

`moq-tokio`'s unbenchmarked hot paths (TLS/QUIC accept bursts, Happy Eyeballs
address racing, and `Reconnect` predecessor drain) have deterministic
workspace-unique `swole` benchmarks wired into Nightly (`sh/gh/nightly.sh`).

Non-goals: optimizing `moq-tokio` or changing public APIs.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ include secondary crate
gaps directly in `0.22.x` using `swole` and wire them into Nightly. Updated
2026-12-10 (maintainer, `/quest-plan` feature audit): dropped the `moq-e2ee`
and `moq-transcribe` benchmark items because `moq-e2ee` is scheduled for
deletion in [delete-e2ee](/quest/0.23/delete-e2ee.md) and `moq-transcribe`
moved to `moq.pro` ([moq-dev/moq.pro#6138](https://github.com/moq-dev/moq.pro/issues/6138)).

Add workspace-unique `swole::bench` targets:

- **`rs/moq-tokio/benches/tokio_connect.rs`:**
  - TLS/QUIC connection-accept burst over loopback/simulated sockets (1, 16,
    64 concurrent handshakes), verifying every session opens and closes
    cleanly (`retained_bytes` check on teardown).
  - Happy Eyeballs (`failover.rs`) address race with unreachable leading
    candidates swept over candidate count (2, 8, 16) on virtual time.
  - `Reconnect` + `GOAWAY` predecessor drain handover under active stream
    traffic.
- Register the workspace-unique `[[bench]]` target (`tokio_connect`) in
  `rs/moq-tokio/Cargo.toml` and wire into `sh/gh/nightly.sh` (checking paired
  Nightly leg runtime stays under 1 hour).

Public API: none. Wire: none.
