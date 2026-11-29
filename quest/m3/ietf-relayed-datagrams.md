# [S] Serve relayed lite-07 datagram tracks to moq-transport subscribers

## Goal

A `moq-transport` subscriber requesting a datagram-only track or a same-name stream+datagram track relayed from a `moq-lite-07` publisher receives its datagrams through a relay (even when no other subscriber has opened the datagram track), instead of failing with `DOES_NOT_EXIST` or receiving only stream groups.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-freeze `moq-lite-07` vs `moq-transport` audit): ✅ fix in `m3` (rejected: leaving relayed datagram tracks broken over `moq-transport`; forbidding same-name stream/datagram collisions).

Caused by [moq-dev/moq#7959](https://github.com/moq-dev/moq/pull/7959).

### Root cause

- When a relay ingests a `moq-lite-07` broadcast, `SourceGuard::new` marks `broadcast.relayed = true` (`rs/moq-net/src/model/broadcast.rs`), so `broadcast.has_local_datagrams()` returns `false`.
- In `rs/moq-net/src/ietf/publisher.rs`, `serving_datagrams` only calls `broadcast.datagrams(name)` when `broadcast.has_local_datagrams()` is true (using passive `broadcast.datagrams_live(name)` on relayed broadcasts), and `ServingStep::Subscribe` computes `datagram_only = broadcast.has_local_datagrams() && !broadcast.publishes_track(name)` (always `false` on relayed broadcasts) and clears `self.datagrams = None` as soon as `broadcast.track(name)` returns `NotFound`.
- As a result, a relayed `moq-lite-07` datagram-only track always fails with `DOES_NOT_EXIST`, and a same-name stream+datagram track never opens the upstream `DATAGRAMS` stream for an IETF subscriber unless another subscriber already opened it.
- Check `js/net/src/ietf/publisher.ts` for the same relayed lookup gap, and check `TrackStatusServe` in `rs/moq-net/src/ietf/publisher.rs` (which currently queries only `broadcast.track()` and ignores datagram-only tracks).

### Fix and tests

- For any datagram-capable `moq-transport` subscription (`max_datagram_size() > 0`) in Rust (`rs/moq-net/src/ietf/publisher.rs`) and JS (`js/net/src/ietf/publisher.ts`), resolve `broadcast.datagrams(name)` independently of `broadcast.track(name)` on relayed broadcasts as well as local ones, so both datagram-only and same-name stream+datagram relayed tracks open upstream datagram demand without waiting for a stream `NotFound` or another subscriber.
- Do not let a missing datagram track fail or stall a valid stream track subscription (and do not let a missing stream track fail a valid datagram-only track); fail the `SUBSCRIBE` only when both lookups fail.
- Add unit/integration tests and an interop case covering `moq-lite-07` publisher -> relay -> `moq-transport` subscriber for both (a) a datagram-only track and (b) a same-name stream+datagram track with no other subscriber open.

Public API: none. Wire: none.

## Related

- [Drop sequence numbers from datagram tracks and key datagrams by timestamp](/quest/m2/datagram-drop-sequence.md) - unifies datagram keys and fixes `moq-transport` timed datagram `group_id` egress
