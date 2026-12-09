# [S] Benchmark moq-e2ee key rotation, moq-transcribe pipelines, and moq-tokio accept/failover on swole

## Goal

Secondary unbenchmarked Rust crate hot paths (`moq-e2ee` key rotation and
keyframe-sized payloads, `moq-transcribe` multi-broadcast audio chunking and
timeline alignment via a `test-support` fake backend, and `moq-tokio`
TLS/QUIC accept bursts, Happy Eyeballs address racing, and `Reconnect`
predecessor drain) have deterministic workspace-unique `swole` benchmarks
wired into Nightly (`sh/gh/nightly.sh`).

Non-goals: optimizing these crates, testing live external transcription APIs
(Deepgram), or changing public non-`test-support` APIs.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ include secondary crate
gaps directly in `0.22.x` using `swole` and wire them into Nightly.

Add or extend workspace-unique `swole::bench` targets:

- **`rs/moq-e2ee/benches/protect.rs`:** extend existing single-size bench with
  a payload size sweep (160 B Opus, 1 KiB, 16 KiB, 64 KiB video keyframe) and
  a key-rotation / generation switchover bench swept over concurrent
  subscribers (1, 16, 64), verifying decrypted byte equality across
  generation boundaries. Keep existing bench IDs stable.
- **`rs/moq-transcribe/benches/transcribe_pipeline.rs`:** expose
  `moq-transcribe`'s existing `#[cfg(test)]` fake backend (`backend.rs`) and
  `Transcriber::with_backend` (`lib.rs`) behind a `test-support` Cargo feature
  (`required-features = ["test-support"]` on the bench target, no public
  non-`test-support` API change). Sweep concurrent broadcasts (1, 8, 32) x
  audio duration/utterance rate, measuring `audio.rs` chunking, `timeline.rs`
  alignment, and caption track emission, verifying exact output caption counts
  and ordering.
- **`rs/moq-tokio/benches/tokio_connect.rs`:**
  - TLS/QUIC connection-accept burst over loopback/simulated sockets (1, 16,
    64 concurrent handshakes), verifying every session opens and closes
    cleanly (`retained_bytes` check on teardown).
  - Happy Eyeballs (`failover.rs`) address race with unreachable leading
    candidates swept over candidate count (2, 8, 16) on virtual time.
  - `Reconnect` + `GOAWAY` predecessor drain handover under active stream
    traffic.
- Register new workspace-unique `[[bench]]` targets (`transcribe_pipeline`,
  `tokio_connect`) in `Cargo.toml` and wire into `sh/gh/nightly.sh` (checking
  paired Nightly leg runtime stays under 1 hour).

Public API: none (fake transcription backend stays behind `test-support`).
Wire: none.
