# [S] Serve relayed lite-07 datagram tracks to moq-transport subscribers

## Goal

A `moq-transport` subscriber requesting a datagram-only track (or a datagram track sharing a name with a stream track) relayed from a `moq-lite-07` publisher receives its datagrams through a relay instead of failing with `DOES_NOT_EXIST`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-freeze `moq-lite-07` vs `moq-transport` audit): ✅ fix in `m3` (rejected: leaving relayed datagram-only tracks broken over `moq-transport`; forbidding same-name stream/datagram collisions).

Caused by [moq-dev/moq#7959](https://github.com/moq-dev/moq/pull/7959).

### Root cause

- When a relay ingests a `moq-lite-07` broadcast, `SourceGuard::new` marks `broadcast.relayed = true` (`rs/moq-net/src/model/broadcast.rs`), so `broadcast.has_local_datagrams()` returns `false`.
- In `rs/moq-net/src/ietf/publisher.rs`, `ServingStep::Subscribe` computes `datagram_only = broadcast.has_local_datagrams() && !broadcast.publishes_track(name)` (always `false` on a relayed broadcast) and clears `self.datagrams = None` as soon as `broadcast.track(name)` returns an error (`NotFound`).
- Unlike `moq-lite-05/06`'s `Legacy::datagrams` fallback (`rs/moq-net/src/lite/publisher.rs`), `ietf/publisher.rs` never falls back to `broadcast.datagrams(name)` on a relayed broadcast, so any relayed `moq-lite-07` datagram-only track fails with `DOES_NOT_EXIST`, and a dual-kind track never pulls datagrams upstream unless a `moq-lite-07` subscriber is already pulling them.
- Also check `TrackStatusServe` in `rs/moq-net/src/ietf/publisher.rs`, which currently queries only `broadcast.track()` and ignores datagram-only tracks.

### Fix and tests

- Mirror `moq-lite-05/06`'s relayed datagram fallback in `rs/moq-net/src/ietf/publisher.rs`: when `broadcast.track(name)` returns `NotFound` on a relayed broadcast (and `max_datagram_size() > 0`), fall back to `broadcast.datagrams(name)` to resolve and serve the relayed datagram track.
- Add unit/integration tests and an interop case covering `moq-lite-07` publisher -> relay -> `moq-transport` subscriber for a datagram-only track (and timed datagrams once [datagram-drop-sequence](/quest/m2/datagram-drop-sequence.md) lands).

Public API: none. Wire: none.

## Related

- [Drop sequence numbers from datagram tracks and key datagrams by timestamp](/quest/m2/datagram-drop-sequence.md) - unifies datagram keys and fixes `moq-transport` timed datagram `group_id` egress
