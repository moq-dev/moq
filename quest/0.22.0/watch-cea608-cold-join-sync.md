# [XS] Sync CEA-608 cold joins cleanly before rendering pop-on captions

## Goal

Make `<moq-watch>`'s CEA-608 decoder wait for a clean sequence boundary after cold join or gap reset before displaying captions (using lenient per-mode sync triggers) so viewers do not see truncated partial pop-on captions, without breaking broadcast encoders that omit optional `ENM` commands or continuous roll-up captions.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11107](https://github.com/moq-dev/moq/issues/11107) (deferred from [moq-dev/moq#10642](https://github.com/moq-dev/moq/pull/10642)). Placed in `0.22.x-later` as Wave 2 patch-safe caption quality.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11107](https://github.com/moq-dev/moq/issues/11107)):
- ✅ Use lenient per-mode sync-in after `reset()`: pop-on syncs on `ENM`, `RCL`, or by skipping the first partial `EOC` swap; roll-up syncs on `RU2-4` or `CR` (starting a fresh line); paint-on syncs on `RDC` (rejected: strict `ENM`-only / `RU2-4`-only sync, which risks dropping cues from non-strict broadcast encoders).

Context:
- In `#10642`, after `reset()` on cold join or gap, any control code addressing the active channel enables character writes in `js/watch/src/text/cea608/decoder.ts`, so joining mid-pop-on between row 1 and row 2 lets `EOC` display only row 2.

Implementation guidance:
- Track an unsynced post-reset state in `js/watch/src/text/cea608/decoder.ts` that suppresses display until one of the lenient per-mode sync boundaries above arrives.
- Add unit tests covering cold join mid-pop-on (with and without `ENM`), roll-up join with `CR` only, paint-on join with `RDC`, and gap recovery.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10642](https://github.com/moq-dev/moq/pull/10642) (`captions608-b`) merges to `main`. Check with `gh pr view 10642 -R moq-dev/moq --json state` (`MERGED`).

## Closes

- [#11107](https://github.com/moq-dev/moq/issues/11107)
