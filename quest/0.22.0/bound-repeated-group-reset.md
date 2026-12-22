# [M] Bound repeated lite-07 group-reset retries

## Goal

A group that a publisher repeatedly fails to send or resets costs a `moq-lite-07` viewer bounded work (never looping indefinitely), and other tracks and broadcasts on the session remain unaffected.

Non-goals: changing wire protocols or public APIs, adding a timer or backoff loop, caching subscription-scoped drops or stream resets as track-wide absence (`Hole::Drop`), or tightening the test/fuzz-only `append_next()` helper in place of bounding remote-peer retries.

## Plan

Decided 2026-12-22 (afk, `/quest-afk`): ✅ narrow [moq-dev/moq#13066](https://github.com/moq-dev/moq/issues/13066) to bounding repeated group-reset retries per reader/fill without caching track-wide `Hole::Drop` (no timer loop, no wire or public API change; respects `drafts/draft-lcurley-moq-lite.md:908-909`), since public publish paths already reject mismatched first-frame timestamps (rejected: tightening the test/fuzz-only `append_next()` helper, which hides the retry loop; recording a track-wide `Hole::Drop`, which violates the `lite-07` `SUBSCRIBE_DROP` relay-caching rule; closing before verifying remote-peer reachability).

Context and verified triage:

- Discovered during [moq-dev/moq#13049](https://github.com/moq-dev/moq/pull/13049): in a `kio::clock::sim` test over `transport::memory::pair`, calling `append_next()` and writing frame 0 at `group.start + 5 ms` made the `lite-07` viewer driver spin past 20,000 polls before a 100 ms sleep returned.
- The issue's first proposed fix (rejecting mismatched first-frame timestamps on public publish paths) is already in place: `append_next()` (`rs/moq-net/src/model/track/producer.rs:702`) is `#[cfg(any(test, feature = "_fuzz"))]` only; public `append_group`, `append_header`, `append_frame`, `create_group`, `create_header`, `claim_group`, and `create_frame` (`rs/moq-net/src/model/track/producer.rs:583-610, 1885-1910`) derive the group's start from its first frame; `FillGroups::accept` (`rs/moq-net/src/model/track/fill.rs:1516-1526`, `rs/moq-net/src/model/group.rs:2129-2131`) already rejects mismatched frame-0 timestamps with `StreamError::TimestampMismatch`; and `moq-transport` enforces the same (`rs/moq-net/src/ietf/subscriber.rs:8562, 8850-8855`).
- What remains is the unbounded viewer retry loop forbidden by `AGENTS.md` (a hostile or broken remote `lite-07` publisher repeatedly resetting a group stream after its `GROUP` header could spin a viewer or relay session).

Steps:

1. **Reproduce with a remote peer (not via `append_next`)**: Write a deterministic `kio::clock::sim` reproduction over `transport::memory::pair` where a remote `moq-lite-07` peer repeatedly opens a group stream, sends the `GROUP` header, and resets the stream (and also check a peer that answers subscriptions/recoveries with `SUBSCRIBE_DROP`). Do not reproduce solely via `append_next()`, which would mask the bug if merely tightened. If investigation proves no remote peer can trigger an unbounded loop over the wire, close/retire this quest and [moq-dev/moq#13066](https://github.com/moq-dev/moq/issues/13066) instead of adding dead complexity.
2. **Trace the exact re-request cycle (header-delivered-then-reset primary)**:
   - **Primary loop (header delivered, then stream reset)**: On the publisher, `GroupServe::poll_serving` flushes the `GROUP` header before reading frame 0 (`rs/moq-net/src/lite/publisher.rs:7958-7965`), then `Clock::encode_delta` (`rs/moq-net/src/lite/group.rs:63-67`) rejects a bad frame and `GroupServe` resets the stream (`rs/moq-net/src/lite/publisher.rs:8204-8215`). Any remote peer can send a `GROUP` header followed by a reset directly. On the subscriber, once the group is accepted and then aborted by the reset (`rs/moq-net/src/lite/subscriber.rs:2026-2038`), `reclaim_aborted` (`rs/moq-net/src/model/track/state.rs:1509-1524`) uncaches the abandoned slot and records it in `eviction.lost` with size `0`. In `Misses`, the fill's `Ok(())` arm (`rs/moq-net/src/model/track/miss.rs:928-961, 999-1004`) sees the accepted group gone from `lookup`, `holdable` / `TrackState::unholdable` (`rs/moq-net/src/model/track/miss.rs:1032-1043, 2887-2899`) lets size-`0` entries through whenever `pool.hold_room(1)` holds, and `lapse` (`rs/moq-net/src/model/track/miss.rs:1050-1055`) re-owes the group for a new fill. Meanwhile `RangeFills::forget_answered` (`rs/moq-net/src/lite/subscriber/fills.rs:266-285`) and `self.recovered` pruning (`rs/moq-net/src/lite/subscriber/fills.rs:584-589`) clear prior fill state once the previous fill ends, so each new fill launches another recovery `SUBSCRIBE`.
   - **Secondary check (`SUBSCRIBE_DROP` refusal path)**: Verify whether a peer answering both the live subscription and its recovery with `SUBSCRIBE_DROP` already terminates as expected (`SubscribeResponse::Drop` -> `Refusal::Scoped` -> single `Recovery` -> `Refusal::Passing(StreamError::NotFound)` at `fills.rs:1083-1085` -> `fill.refuse_groups` -> `Misses` `Err(_)` arm at `rs/moq-net/src/model/track/miss.rs:973-976`, which passes `settle`'s lost runs to `settle_refusal` and gives up rather than re-asking), and confirm no edge case re-enters a loop there either.
3. **Bound retries per reader or fill (never record track-wide `Hole::Drop`)**:
   - Bound recovery/re-ask attempts per reader or fill (e.g. give the group up for the readers waiting now via `Misses::give_up` / `fill.refuse_groups` once a bounded recovery attempt aborts or fails, or distinguish an aborted/reset group from a cache eviction so `Misses::lapse` does not re-ask it indefinitely).
   - **Do not** record a track-level `Hole::Drop` (`Refusal::Lost` -> `fill.drop_groups`): `drafts/draft-lcurley-moq-lite.md:908-909` specifies that `SUBSCRIBE_DROP` speaks for its subscription alone and a relay MUST NOT cache it as the group's absence, and `a_scoped_drop_is_recovered_once` (`rs/moq-net/src/lite/subscriber/fills/tests.rs:41`) enforces `"answered, never lost"` so transient resets (such as `TOO_FAR_BEHIND` or eviction) do not poison later viewers on a relay.
   - Never add a timer or backoff loop and never change the wire protocol or public API. Preserve single-shot recovery when a live subscription drops a group that a recovery actually serves, and ensure other tracks and broadcasts on the same session remain unaffected.
4. **Check JS parity (`js/net`)**: `js/net/src/lite/fills.ts` and `js/net/src/track.ts` (`#lose`) mirror Rust's `RangeFills` and `drop_received`. Verify whether `@moq/net` has the same loop under a remote peer repeatedly sending a `GROUP` header and resetting the stream (or dropping it), and mirror the fix and regression test there if present.
5. **Verify**: Add a deterministic remote-peer regression test asserting bounded poll and subscribe counts when a publisher repeatedly sends a `GROUP` header and resets the stream, and confirming another track and broadcast on the same session keep delivering normally; confirm the test fails before the fix and passes after. Run `just test rs` (plus `just test js` if `js/net` changes) and `just ci`.

Public API: none (behavior fix). Wire: none. Downstreams (`moq-net` / `@moq/net` consumers) require no migration and inherit bounded viewer behavior on pin bump.

## Closes

- [#13066](https://github.com/moq-dev/moq/issues/13066)

## Related

- [moq-dev/moq#13049](https://github.com/moq-dev/moq/pull/13049) - discovered the lite-07 poll loop while adding idle session tests
- [moq-dev/moq#13001](https://github.com/moq-dev/moq/pull/13001) - also edits `rs/moq-net/src/lite/subscriber.rs` (coordinate if still open)
- [moq-dev/moq#12999](https://github.com/moq-dev/moq/pull/12999) - also edits `rs/moq-net/src/lite/subscriber.rs` (coordinate if still open)
