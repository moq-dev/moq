# [S] Fix late SUBSCRIBE_DROP recovery aborts and JS drop/OLD naming

## Goal

A delayed `SUBSCRIBE_DROP` on `moq-lite-07` never aborts an independent recovery's group copy (matching draft lines 903-904), `@moq/net` matches Rust and the draft on `SUBSCRIBE_DROP` vs `SUBSCRIBE_OLD` naming (publisher-only expiry and give-up-time budget capture), and `drafts/draft-lcurley-moq-lite.md` line 938 accurately specifies the `SUBSCRIBE_OLD` `Max Age` rule before `lite-07` freezes.

Non-goals: broader mid-group recovery provenance across routes (tracked in [recover-group-provenance](/quest/m3/recover-group-provenance.md)).

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10278](https://github.com/moq-dev/moq/issues/10278)): ✅ land in `m2` gating [lite07-finalize](/quest/m2/lite07-finalize.md), since item 3 updates the `moq-lite-07` draft text and items 1-2 fix lite-07 wire conformance in Rust and JS ahead of the freeze.

Caused by:
- [moq-dev/moq#10138](https://github.com/moq-dev/moq/pull/10138) - split lite-07 drops into `SUBSCRIBE_DROP`/`SUBSCRIBE_SKIP`/`SUBSCRIBE_OLD` with these three remaining mismatches (found by retroactive Codex review).

Fixes (each with a failing-first regression test):
1. **Late `SUBSCRIBE_DROP` vs independent recovery (`rs/moq-net/src/model/track.rs:6249`, `rs/moq-net/src/lite/subscriber.rs:16487`)**: `drop_received` currently aborts an independent recovery's copy if a delayed `SUBSCRIBE_DROP` arrives after the recovery's group header, contradicting `drafts/draft-lcurley-moq-lite.md:903-904`. Abort only groups this subscription's own streams are writing.
2. **JS publisher-only expiry naming (`js/net/src/track.ts:4362`)**: JS names a publisher-only expiry `OLD` where Rust and `drafts/draft-lcurley-moq-lite.md:939` say `DROP`. Name the unclamped budget (`DROP`) and flip the test to match Rust and the draft.
3. **JS give-up-time `OLD` budget (`js/net/src/publisher.ts:2804`) and draft wording (`drafts/draft-lcurley-moq-lite.md:938`)**: capture `requested.narrowest()` when the hole is queued rather than at flush time so a later widening never claims a wider budget, and reword draft line 938 to state the exact rule clearly.

Validate with `just check`, `just drafts check`, and `just test interop --all`.

Public API: none. Wire: lite-07-wip draft wording and JS wire conformance before freeze.

## Closes

- [#10278](https://github.com/moq-dev/moq/issues/10278)

## Related

- [A recovered group's too-old verdict is judged by the request that delivered it](/quest/m3/recover-group-provenance.md) - related recovery provenance work
