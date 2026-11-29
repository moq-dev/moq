# [S] Serve relayed lite-07 datagram tracks to moq-transport subscribers

## Goal

A `moq-transport` subscriber requesting a datagram-only track relayed from a `moq-lite-07` publisher receives its datagrams through a relay instead of failing with `DOES_NOT_EXIST`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-freeze `moq-lite-07` vs `moq-transport` audit, updated after PR [moq-dev/moq#9911](https://github.com/moq-dev/moq/pull/9911) review): ✅ fix relayed datagram-only tracks in `m3` (rejected: leaving relayed datagram-only tracks broken over `moq-transport`; supporting mixed same-name stream+datagram forwarding from kind-aware sources over `moq-transport`, which [datagram-drop-sequence](/quest/m2/datagram-drop-sequence.md) skips).

Caused by [moq-dev/moq#7959](https://github.com/moq-dev/moq/pull/7959).

### Root cause

- When a relay ingests a `moq-lite-07` broadcast, `SourceGuard::new` marks `broadcast.relayed = true` (`rs/moq-net/src/model/broadcast.rs`), so `broadcast.has_local_datagrams()` returns `false`.
- For a relayed `moq-lite-07` datagram-only track with no active subscriber, `broadcast.track(name)` returns `Ok(track::Consumer)` (a lazy stream handle) rather than a synchronous `Err(Error::NotFound)`. The upstream refusal arrives later when `SubscribeTrack::poll` resolves and records `self.stream_error`.
- In `rs/moq-net/src/ietf/publisher.rs`, `ServingStep::Subscribe` computes `datagram_only = broadcast.has_local_datagrams() && !broadcast.publishes_track(name)` (always `false` on relayed broadcasts) and clears `self.datagrams = None` once `self.stream_error` is set, never opening `broadcast.datagrams(name)`.
- Also check `js/net/src/ietf/publisher.ts` for the same relayed lookup gap, and check `TrackStatusServe` in `rs/moq-net/src/ietf/publisher.rs` (which currently queries only `broadcast.track()` and ignores datagram-only tracks).

### Fix and tests

- On a datagram-capable `moq-transport` subscription (`max_datagram_size() > 0`) in Rust (`rs/moq-net/src/ietf/publisher.rs`) and JS (`js/net/src/ietf/publisher.ts`), trigger the `broadcast.datagrams(name)` fallback from a typed track-absence outcome (`Error::NotFound` / `StreamError::NotFound`) when the upstream stream subscription resolves (`self.stream_error` in Rust, and the resolved stream-lookup refusal in JS), mirroring `moq-lite-05/06`'s `Legacy::datagrams` fallback. Do not fail the `SUBSCRIBE` until the fallback datagram lookup also resolves as absent/failed.
- Keep stream precedence for kind-aware (`lite-07` / local) sources per [datagram-drop-sequence](/quest/m2/datagram-drop-sequence.md) (do not forward datagrams beside an existing stream track from a kind-aware source, while preserving datagram forwarding for `moq-transport` upstreams).
- Add unit/integration tests and an interop case covering `moq-lite-07` publisher -> relay -> `moq-transport` subscriber for a datagram-only track with no other subscriber open (plus `TRACK_STATUS` on a relayed datagram-only track).

Public API: none. Wire: none.

## Related

- [Drop sequence numbers from datagram tracks and key datagrams by timestamp](/quest/m2/datagram-drop-sequence.md) - unifies datagram keys, scopes kind-aware `moq-transport` datagram egress to datagram-only tracks, and fixes `OBJECT_DATAGRAM.group_id`
