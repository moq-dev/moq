# [S] Fix late SUBSCRIBE_DROP recovery aborts and JS drop/OLD naming

## Goal

A delayed `SUBSCRIBE_DROP` on `moq-lite-07` never aborts an independent recovery's group copy (matching draft lines 903-904), and `@moq/net` matches Rust and the lite-07 draft on `SUBSCRIBE_DROP` vs `SUBSCRIBE_OLD` naming (publisher-only expiry and enqueue-time `OLD` budget capture in both pre- and post-`SUBSCRIBE_START` states) before `lite-07` freezes.

Non-goals: broader mid-group recovery provenance across routes (tracked in [recover-group-provenance](/quest/m3/recover-group-provenance.md)); rewriting `heldNarrowest` (`js/net/src/lite/publisher.ts:1929-1958, 2198`) or `drafts/draft-lcurley-moq-lite.md:938`, which already handle pre-`SUBSCRIBE_START` held drops once queued into `sendHole`.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10278](https://github.com/moq-dev/moq/issues/10278)): ✅ land in `m2` gating [lite07-finalize](/quest/m2/lite07-finalize.md), since items 1-3 fix lite-07 wire conformance in Rust and JS ahead of the freeze.

Caused by:
- [moq-dev/moq#10138](https://github.com/moq-dev/moq/pull/10138) - split lite-07 drops into `SUBSCRIBE_DROP`/`SUBSCRIBE_SKIP`/`SUBSCRIBE_OLD` with these three remaining mismatches (found by retroactive Codex review).

Fixes (each with a failing-first regression test):
1. **Late `SUBSCRIBE_DROP` vs independent recovery (`rs/moq-net/src/model/track.rs:6249`, `rs/moq-net/src/lite/subscriber.rs:16487`)**: `drop_received` currently aborts an independent recovery's copy if a delayed `SUBSCRIBE_DROP` arrives after the recovery's group header, contradicting `drafts/draft-lcurley-moq-lite.md:903-904`. Abort only groups this subscription's own streams are writing.
2. **JS publisher-only expiry naming (`js/net/src/track.ts:4362`)**: JS names a publisher-only expiry `OLD` where Rust and `drafts/draft-lcurley-moq-lite.md:939` say `DROP`. Name the unclamped budget (`DROP`) and flip the test to match Rust and the draft.
3. **JS queued `OLD` budget at enqueue time (`js/net/src/lite/publisher.ts:2804`)**: when a Group Stream fails with `StreamCode.Old` (`budget === undefined`), line 2804 pushes `{ reason: "old" }` onto `pendingDrops` without a budget, so `sendHole` / `heldNarrowest` (`lines 1929-1958`) and `holeMessage` (`line 2198`) first see `requested.narrowest()` only when `pendingDrops` drains (`lines 2379-2385`). In both answer states (before the first `SUBSCRIBE_START`, where a relay can already serve a Group Stream, and after `SUBSCRIBE_START`), a `SUBSCRIBE_UPDATE` that widens the budget between enqueue and drain causes `SUBSCRIBE_OLD` to name the wider budget. Capture `requested.narrowest()` when pushing onto `pendingDrops` in both answer states (emitting `staleHole(narrowest)` when finite, or `dropHole()` when none), apply the existing `heldNarrowest` rule before encoding, leave draft line 938 intact, and test a widening between enqueue and drain both before and after the first `SUBSCRIBE_START`.

Validate with `just check` and `just test interop --all`.

Public API: none. Wire: Rust and JS lite-07 wire conformance before freeze.

## Closes

- [#10278](https://github.com/moq-dev/moq/issues/10278)

## Related

- [A recovered group's too-old verdict is judged by the request that delivered it](/quest/m3/recover-group-provenance.md) - related recovery provenance work
