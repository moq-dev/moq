# [S] Benchmark moq-lite-07 high-stream-count sessions (up to 10,000 tracks) and bulk reconnect storms on swole

## Goal

`rs/moq-net/benches/session.rs` and `rs/moq-relay/benches/session.rs` cover
`moq-lite-07` single-session subscription density up to 10,000 concurrent
active tracks (with sparse per-tick updates and deflate-compressed `moq-json`
snapshots) and a cold-session bulk-subscribe reconnect storm up to 10,000
tracks with `swole` timing and `retained_bytes` per subscribed track, running
in the existing `rust-session` and `rust-relay` Nightly legs.

Non-goals: optimizing session stream limits, changing wire framing, or
duplicating existing `dash_relays` (`moq-lite-06`/`moq-transport-22`),
`delivery_compression`, or `session_churn_*` cases.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): extend existing `swole`
session benches in `0.22.x`, wired into Nightly.

In `rs/moq-net/benches/session/mod.rs`, `dash_relays` already covers the
4,200-track `PROD` shape (35 relays x 5 projects x 24 tracks) on `moq-lite-06`
and `moq-transport-22`, `delivery_compression` already sweeps compressed
delivery, and `session_join_*`/`session_churn_*` cover small-scale joins and
churn. What remains uncovered is `moq-lite-07` scaling from 1,000 to 10,000
concurrent tracks on a single viewer session (the stream-grant cliff seen on
large multi-tenant telemetry consumers) and measuring per-track `retained_bytes`
across a cold-session bulk-subscribe reconnect burst.

Extend `rs/moq-net/benches/session/mod.rs` (shared by `moq-net` and
`moq-relay` `session` targets):

- **High stream-count sparse tick (`session_high_streams`):** on
  `moq-lite-07`, sweep active tracks on one viewer session (1,000, 4,000,
  10,000) x update fraction (1%, 10% of tracks updating per tick) carrying
  `Compression::Deflate` `moq-json` snapshot frames alongside a plain-frame
  control. Verify every updated frame decodes intact.
- **Cold-session bulk reconnect storm (`session_reconnect_storm`):** on
  `moq-lite-07`, establish one fresh session and subscribe to N already-live
  tracks (1,000, 4,000, 10,000) in a single burst, timing establishment
  through first delivered frame on every track and returning the session so
  `swole`'s `retained_bytes` reports live heap per subscribed track.
- Keep existing bench IDs unchanged so Nightly trend history carries over, and
  confirm `rust-session` and `rust-relay` paired Nightly runtime stays well
  under 1 hour.

Public API: none. Wire: none.
