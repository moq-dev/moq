# [S] Serve relayed lite-07 datagram tracks to moq-transport subscribers

## Goal

A `moq-transport` subscriber requesting a datagram-only track relayed from a `moq-lite-07` publisher receives its datagrams through a relay instead of failing with `DOES_NOT_EXIST`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-freeze `moq-lite-07` vs `moq-transport` audit, updated after PR [moq-dev/moq#9911](https://github.com/moq-dev/moq/pull/9911) round-3 review): ✅ fix relayed datagram-only tracks in `m3` (rejected: leaving relayed datagram-only tracks broken over `moq-transport`; supporting mixed same-name stream+datagram forwarding over `moq-transport`, which [datagram-drop-sequence](/quest/m2/datagram-drop-sequence.md) removes).

Caused by [moq-dev/moq#7959](https://github.com/moq-dev/moq/pull/7959).

### Root cause

- When a relay ingests a `moq-lite-07` broadcast, `SourceGuard::new` marks `broadcast.relayed = true` (`rs/moq-net/src/model/broadcast.rs`), so `broadcast.has_local_datagrams()` returns `false`.
- In `rs/moq-net/src/ietf/publisher.rs`, `ServingStep::Subscribe` computes `datagram_only = broadcast.has_local_datagrams() && !broadcast.publishes_track(name)` (always `false` on relayed broadcasts) and clears `self.datagrams = None` as soon as `broadcast.track(name)` returns `NotFound`.
- As a result, any relayed `moq-lite-07` datagram-only track fails with `DOES_NOT_EXIST` for `moq-transport` subscribers.
- Also check `js/net/src/ietf/publisher.ts` for the same relayed lookup gap, and check `TrackStatusServe` in `rs/moq-net/src/ietf/publisher.rs` (which currently queries only `broadcast.track()` and ignores datagram-only tracks).

### Fix and tests

- On a datagram-capable `moq-transport` subscription (`max_datagram_size() > 0`) in Rust (`rs/moq-net/src/ietf/publisher.rs`) and JS (`js/net/src/ietf/publisher.ts`), when `broadcast.track(name)` fails with `NotFound` on a relayed broadcast, fall back to `broadcast.datagrams(name)` to open upstream datagram demand and serve the datagram-only track (matching local datagram-only track serving). Do not forward datagrams when a stream track exists at that name (per [datagram-drop-sequence](/quest/m2/datagram-drop-sequence.md)).
- Add unit/integration tests and an interop case covering `moq-lite-07` publisher -> relay -> `moq-transport` subscriber for a datagram-only track with no other subscriber open.

Public API: none. Wire: none.

## Related

- [Drop sequence numbers from datagram tracks and key datagrams by timestamp](/quest/m2/datagram-drop-sequence.md) - unifies datagram keys, limits `moq-transport` datagram egress to datagram-only tracks, and fixes `OBJECT_DATAGRAM.group_id`
