# [S] Benchmark high-stream-count sessions and reconnect subscribe storms on swole

## Goal

`rs/moq-net/benches/session.rs` and `rs/moq-relay/benches/session.rs` measure
single-session subscription density up to 10,000 concurrent active tracks
(including compressed `moq-json` snapshot feeds and full reconnect subscribe
storms) with `swole` timing and `retained_bytes` counters, running in the
existing `rust-session` and `rust-relay` Nightly legs.

Non-goals: optimizing session stream limits or changing wire framing.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): extend existing `swole`
session benches in `0.22.x`, wired into Nightly.

Multi-tenant telemetry and cluster-stats consumers hold thousands of
concurrent subscribed tracks on a single session (approaching and exceeding
10,000 streams during reconnect storms, many carrying deflate-compressed JSON
snapshots). Existing `dash_*` cases in `rs/moq-net/benches/session/mod.rs`
test small counts without exercising high stream counts or reconnect bursts.

Extend `rs/moq-net/benches/session/mod.rs` (shared by `moq-net` and
`moq-relay` `session` targets):

- **High stream-count steady tick (`session_high_streams`):** sweep active
  tracks on one viewer session (256, 2048, 8192) x update fraction (1%, 10% of
  tracks updating per tick), including a `Compression::Deflate` JSON snapshot
  variant alongside plain frames. Verify every updated frame decodes intact.
- **Reconnect subscribe storm (`session_reconnect_storm`):** establish a fresh
  session and subscribe to N already-live tracks (256, 2048, 8192) in a burst,
  measuring time to first frame on every track plus `retained_bytes` per
  subscribed track.
- Keep existing bench IDs unchanged so Nightly trend history carries over, and
  confirm `rust-session` and `rust-relay` paired Nightly runtime stays well
  under 1 hour.

Public API: none. Wire: none.
