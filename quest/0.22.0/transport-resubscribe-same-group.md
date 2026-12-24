# [S] Deliver a moq-transport group whole after cancelling before its head arrives

## Goal

A `moq-transport` viewer (drafts 18, 20, and 22) that subscribes to an open group, cancels the subscription before the group's head arrives, and immediately resubscribes to the same group receives the group whole instead of rejecting the second join's fill as `Duplicate` and dropping the tail, backed by a regression test covering drafts 18, 20, and 22.

Non-goals: replacing the `Fill` head/tail handoff with flights (tracked separately in [ietf-fill-refill](/quest/0.24/ietf-fill-refill.md)), or changing public API or wire formats.

## Plan

Imported 2026-12-23 from [#13293](https://github.com/moq-dev/moq/issues/13293).

Verified on `origin/main`:
- `rs/moq-net/tests/integration/rejoin.rs:197` (`rejoin_mid_group_keeps_the_head_for_later_readers`) tests rejoining an open group across `moq-lite-{05,06,07}` and `moq-transport-{18,22}`, but reads the first frame (`a0`) before dropping the first subscription, so it never exercises cancelling a join *before* the head arrives.
- `rs/moq-net/src/ietf/subscriber.rs:6763` (`OpenGroup::cut`), `:6913` (`OpenStep::ClaimTail`), `:7465` and `:8818` (`open_fill_group`): [moq-dev/moq#13368](https://github.com/moq-dev/moq/pull/13368) (merged at `e62bf65357`) added `OpenGroup::cut` so an empty tail stream that does not claim `FIRST_OBJECT` opens no group unless a head is waiting for it, and allowed a repeated whole stream to continue an existing head.
- `rs/moq-cli/src/follow.rs:58-83` (`Follower::source`) probes `source.catalog::<()>(format)` and drops that catalog consumer before returning `moq_mux::Source`; `rs/moq-cli/src/subscribe.rs:628,806` (`Subscribe::stream` / `run_ts`) then calls `source.catalog(...)` again, which is why `moq export` rapidly unsubscribes from and resubscribes to the same `catalog.json` group at startup.

Steps (repro-first):
1. **Write the regression test** in `rs/moq-net/tests/integration/rejoin.rs` (beside `rejoin_mid_group_keeps_the_head_for_later_readers`) covering `moq-transport-18`, `moq-transport-20`, and `moq-transport-22` (plus `moq-lite-07` as a control):
   - Set up publisher -> relay A -> relay B (cold copy) -> viewer (or the minimal hop count that reproduces the cold copy + joining FETCH / fill path) with an open group (like `catalog.json`).
   - Subscribe, cancel the subscription *before* the group's head arrives (for example right after `SUBSCRIBE_OK` while the fill head has not landed), and immediately resubscribe to the same group.
   - Assert the second subscription receives the group whole (with its head frame and subsequent frames) rather than failing the fill with `Duplicate` and dropping the tail (`no fill to stitch a mid-group stream onto`).
2. **Check whether [moq-dev/moq#13368](https://github.com/moq-dev/moq/pull/13368) already fixed it**:
   - Verify the new regression test against `main` and with `#13368` (`e62bf65357`) locally reverted.
   - If the test fails with `#13368` reverted and passes on `main` (and no other pre-head cancel timing leaves a stale group claim on the copy), keep the regression test and close `#13293`.
   - Otherwise, locate what the cancelled first join leaves behind in `rs/moq-net/src/ietf/subscriber.rs` that causes `open_fill_group` (`track.claim_unopened`) to return `None` / `Error::Duplicate`, and release or reuse that stale group claim on cancel so the second join receives the group whole.
3. **Optional `moq-cli` startup round-trip cleanup**: check whether `Follower::source` (`rs/moq-cli/src/follow.rs`) can hand its already-opened catalog consumer to `Subscribe` (`rs/moq-cli/src/subscribe.rs`) instead of dropping and reopening `catalog.json` (saving a round trip on every version). Keep this optional and clean across `follow::serving` callers (`main.rs`, `hls.rs`, `rtmp.rs`, `webrtc.rs`, `report.rs`), and never rely on it to hide the `moq-net` bug.
4. Run `just check` and the `moq-net` integration tests (plus `moq-cli` tests if step 3 is included).

Public API: none. Wire: none.

## Closes

- [#13293](https://github.com/moq-dev/moq/issues/13293)

## Related

- [A moq-transport group head is a flight](/quest/0.24/ietf-fill-refill.md) - replaces the `Fill` head/tail handoff in `0.24` (do not fold this fix into it)
- [moq-dev/moq#13368](https://github.com/moq-dev/moq/pull/13368) - merged fix adding `OpenGroup::cut` to ignore empty tail streams on `moq-transport-20` and newer
