# [M] Resume past salvaged frames when a relay re-subscribes after upstream death

## Goal

When a relay's upstream dies mid-group and the relay re-subscribes through the same next hop, the new subscription starts from `Position(group, next_frame)` past the frames already salvaged/held in the failed copy rather than re-requesting the whole group from frame 0, so already-received frames do not cross that link twice. Switch `route_audit::failures` (`rs/moq-net/tests/integration/route_audit/failures.rs:107-182`) from one-frame groups (`Feed::start`) to 10-frame groups (`Feed::grouped(vec![source.track.clone()], "P", 10)`, introduced by [moq-dev/moq#14181](https://github.com/moq-dev/moq/pull/14181)) so the sweep continuously covers multi-frame groups (seeds 2, 13, 33, 35, 43, and 46 in `0..50` currently duplicate frames under 10-frame groups).

Non-goals:
- Mid-group frame resume in `js/net`: `js/net/src/resume.ts:1080-1082` explicitly documents that "a JS switch resumes no group partway, so it has no frame to stop the old copy at" (known JS gap, out of scope here).
- Public API or wire changes: `moq-lite-07` already supports `Position(group, frame)` range anchors (`drafts/draft-lcurley-moq-lite.md:113-118`, `drafts/draft-lcurley-moq-lite.md:824`, `rs/moq-net/src/lite/subscriber/subscribe.rs:19-61` `wire_ranges`).

## Plan

Imported 2026-12-25 from [#14240](https://github.com/moq-dev/moq/issues/14240).

### 1. Reproduce and trace the failed-copy handoff path

- Switch `failures()` (`rs/moq-net/tests/integration/route_audit/failures.rs:126`) locally to `Feed::grouped(vec![source.track.clone()], "P", 10)` and reproduce `MOQ_ROUTE_SEED=2 MOQ_ROUTE_CASES=1` on `route_audit::failures::failures_at_one_instant::seeded` (`rs/moq-net/tests/integration/route_audit/failures.rs:186-203`), where frames `P:110`..`P:117` currently cross `R1 -> R2` twice.
- Confirm the exact handoff path before editing:
  - `Reader::boundary()` (`rs/moq-net/src/model/resume/reader.rs:1201-1206`) and `Reader::held_at()` (`rs/moq-net/src/model/resume/reader.rs:689-696`) look up the boundary group through `Consumer::peek_group()` (`rs/moq-net/src/model/track/consumer.rs:534-543`), which filters through `Slot::serves_end()` (`rs/moq-net/src/model/track/slot.rs:74-77`) and treats aborted groups as a miss.
  - That miss forces `Resume::Whole` (`rs/moq-net/src/model/resume/subscriber.rs:1155-1174`) even while salvaged frames from frame 0 still sit in `group::Handoff` (`rs/moq-net/src/model/group/state.rs:447-478`, `Extent::frames_from_first` at `rs/moq-net/src/model/group/state.rs:436-438`, held on `Recover::handoff` in `rs/moq-net/src/model/resume/recover.rs:18-20`).

### 2. Resume past salvaged prefix on failed-copy re-subscribe

- Fix `rs/moq-net` so the new subscription starts from `Position(group, next_frame)` past the salvaged contiguous frame prefix of the failed copy's boundary group and lends that head to the replacement copy, without skipping missing frames, splicing across identities, or breaking recovery when the failed group has no usable prefix from frame 0.

### 3. Switch `route_audit::failures` to multi-frame groups and verify

- Switch `route_audit::failures` (`rs/moq-net/tests/integration/route_audit/failures.rs:126`) to `Feed::grouped(vec![source.track.clone()], "P", 10)`.
- Add a minimal deterministic regression test for mid-group upstream death followed by same-next-hop re-subscribe asserting zero duplicate frames and seamless delivery.
- Run `MOQ_ROUTE_SEED=2 MOQ_ROUTE_CASES=1`, seeds `13`, `33`, `35`, `43`, and `46`, plus a 50-case sweep (`MOQ_ROUTE_CASES=50`) of `route_audit::failures::failures_at_one_instant::seeded`.
- Run `verify-resume` (or the `klaw` resume model if `ResumeReader.tla` has been retired by then) and `verify-failover`, plus `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Required

- [Prevent a group from crossing a relay link twice on simultaneous relay deaths](/quest/0/group-crosses-link-twice.md) - lands the live-only `Continues` handover and `Feed::grouped` helper ([moq-dev/moq#14181](https://github.com/moq-dev/moq/pull/14181))
- [Exempt zero-overlap cancel-then-resubscribe from route_audit doubled check](/quest/0.22.0/test-flakes-10/cancel-resubscribe-doubled-audit.md) - clears seed 35 under `route_audit::failures` so the 50-seed multi-frame sweep (`0..50`) passes cleanly

## Closes

- [#14240](https://github.com/moq-dev/moq/issues/14240)

## Related

- [Preserve read completion and verdicts across route replacement](/quest/0.22.0/cache-oracle-bugs/route-handover-verdicts.md) - sibling `rs/moq-net/src/model/resume/reader.rs` route-handover work
- [Prove moq-net resume reader invariants with klaw and retire ResumeReader.tla](/quest/0.22.0/moq-net-resume-reader.md) - replaces `ResumeReader.tla` with a `klaw` resume model
