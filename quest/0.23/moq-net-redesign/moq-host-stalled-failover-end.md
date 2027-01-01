# [S] Fix stalled-source failover track-end delivery and post-end monitoring

## Goal

Fix stalled-source failover end-of-track delivery and post-end health monitoring across `rattle/moq_wire_lite`, `rattle/track_bridge`, and `rattle/moq_host`: record `Feed`'s requested `Start::Position` floor so finished-track `Response::Start(None)` + `Response::End` completes cleanly, unfollow `health_monitor::Monitor` whenever `TrackBridge` finishes (`Line::is_over()`) via `end`/`skip`/`drop_groups`, and remove the `#15132` `is_told` workaround in `rattle/moq_host/tests/failover.rs` with negative-control regression tests across all supported versions.

Non-goals: changing `moq-lite-01..07` wire framing, altering `moq_lite08::Pull` semantics, or patching legacy `rs/moq-net`.

## Plan

Settled triage decision (2026-12-31, `/quest-import` [#15132](https://github.com/moq-dev/moq/issues/15132)): ✅ fix the unfixed `moq_wire_lite::Feed` `Start::Position` floor loss on finished tracks and `TrackBridge` post-end monitor leaks in a dedicated `[S]` quest after [moq-host-features.md](/quest/0.23/moq-net-redesign/moq-host-features.md) and [moq-host-protocols.md](/quest/0.23/moq-net-redesign/moq-host-protocols.md), gating [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) (rejected: fixing directly on `main` without `failover.rs`; closing as already fixed by `#15092` despite unfixed `Feed`/`TrackBridge` bugs; folding into parallel [rattle-protocol-bounds-and-liveness.md](/quest/0.23/moq-net-redesign/rattle-protocol-bounds-and-liveness.md) or large `#15092`; deferring to `0.23.x`).

### Root causes and fixes

- **A1+A2 verification (`moq_host`)**: Verify PR `#15092` (`e0f28b2e6d`) landed both `Kind::Sizes | Kind::Times => None` (no `health_monitor` on 0-byte metadata/probe tracks) and threading `wanted.is_meta` into `Parts::subscribed` (`rattle/moq_host/src/track.rt`), eliminating the probe-track monitor feedback loop and local-publisher bogus metadata framing.
- **Root Cause B (`rattle/moq_wire_lite/src/feed.rt:95-111,180-204,392-407`)**: `Feed::new` drops the `Start::Position { group, .. }` floor (unlike `rattle/moq_lite08/src/pull.rt:216`, which keeps `requested_floor`). When `Line::start()` (`rattle/track_bridge/src/line.rt:389-407`) fails over with `Start::Position { group: edge, frame: 0 }` onto a finished `moq-lite-07` peer (`end == edge`), `Serving` (`rattle/moq_wire_lite/src/serve.rt:532-556,1365-1395`) emits `Response::Start { start: None, edge: Edge::Largest { group: last, .. } }` + `Response::End { group: end }` and closes with `FIN`. `Feed::said` maps `(Edge::Largest { group }, None) => Some(group)`, so `Feed::finish` stalls on `self.told.gap(live_key.unwrap_or(end), end)` forever and clean `FIN` hits `bridge.failed(...)`. Fix by distinguishing `Start::Latest` (`requested_from = None`) from `Start::Position { group: floor, .. }` (`requested_from = Some(floor)`) without breaking `moq-lite-01..04` (which have no `Response::End`).
- **Root Cause C (`rattle/track_bridge/src/bridge.rt:294-317`)**: `TrackBridge::{end,skip,drop_groups}` omit `self.watch(monitor, desk)` when `Line::is_over()` becomes `true` after `finish` (once `Line::is_over()` holds, `Line::settle` at `rattle/track_bridge/src/line.rt:995-999` leaves both `Next` and `Active`, so `Line::peer()` is already `None`), leaking active `Monitor` watches after track end. Do not unfollow on `ending.is_some()` alone: while `!is_over()`, another source may still owe groups and must remain monitored for stalls. Call `self.watch(monitor, desk)` after `end`/`skip`/`drop_groups`, keep `rattle/track_bridge/specs/Lib.antt` green under `snek prove`, and update all callers across `moq_wire_lite`, `moq_lite08`, `moq_wire_ietf`, `moq_host`, and test harnesses.
- **Remove workaround & add regression tests**: Remove the `#15132` `is_told` skip in `rattle/moq_host/tests/failover.rs:480-482` (`a_cold_relay_has_whole_groups`), confirming the local relay reader (`reader.at == 3`) always receives `Got::Finished` across the full `WITH` matrix, plus dedicated unit/negative-control tests for Root Causes B and C (that fail without the fix), including a negative control where a remaining source stalls after `ending` is set (`!is_over()`) and the monitor still detects the stall and reroutes.

### Verification

- `cargo nextest run --manifest-path rattle/moq_host/Cargo.toml --test failover`
- `cargo nextest run --manifest-path rattle/lite07_cases/Cargo.toml`
- `cargo nextest run --manifest-path rattle/bridge_cases/Cargo.toml`
- `snek prove --write track_bridge moq_wire_lite bridge_cases lite07_cases moq_host && snek upload --check`
- `just rattle && just rattle-rust`

Public API: none. Wire: none.

## Role

- advice - Rattle protocol state machine in `moq-net-redesign`

## Required

- [Add datagrams, track lists, on-demand tracks, FetchHandler, deflate, and the cache governor to rattle/moq_host](/quest/0.23/moq-net-redesign/moq-host-features.md) - introduces `failover.rs` and `health_monitor` wiring
- [Add moq-lite-08, kixel-00, and moq-transport sessions to rattle/moq_host](/quest/0.23/moq-net-redesign/moq-host-protocols.md) - lands A1+A2 `track.rt` fixes from `e0f28b2e6d` and expands `failover.rs` across `moq-lite-01..08`, `kixel-00`, and `moq-transport`

## Closes

- [#15132](https://github.com/moq-dev/moq/issues/15132)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - gated on this fix

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
