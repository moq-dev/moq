# [S] Revise pending audio warmup when initial SUBSCRIBE_SKIP arrives late

## Goal

`@moq/watch` and `moq-audio` revise pending first-frame warmup trimming when an initial `SUBSCRIBE_SKIP` covering `0..first_group` arrives before decoded output, without adding waits or weakening mid-stream warmup.

## Plan

Imported 2026-12-20 from [#12644](https://github.com/moq-dev/moq/issues/12644).

Root cause: `Terminal.update` (`js/watch/src/audio/terminal.ts`) and `moq-audio`'s `Consumer` (`rs/moq-audio/src/decode/consumer.rs`) commit the first-frame warmup cutoff once when the first frame is read by checking `isSkipped(0n, read.group)` / `is_skipped(0..group)`. Because `moq-lite-07` sends `SUBSCRIBE_START` before `SUBSCRIBE_SKIP`, a first group arriving ahead of the initial skip locks in warmup trimming even when the skip arrives before decoded samples are trimmed (`Terminal.span` / `trim_warmup`).

Steps:
- Retain the first-frame warmup state (or the first group key) until decoded samples are actually trimmed so that if `isSkipped(0..first_group)` becomes true before decoded output is emitted, pending first-frame warmup trimming is dropped while keeping codec pre-skip intact.
- Do not add any wait for skip evidence that might never arrive, and keep true mid-stream warmup trimming unchanged whenever `0..first_group` is not skipped.
- Add regression tests covering delayed initial `SUBSCRIBE_SKIP` arrival before decoded output (and true mid-stream warmup control) in both `js/watch/src/audio/terminal.test.ts` and `rs/moq-audio/src/decode/consumer.rs`.

Public API: none. Wire: none.

## Closes

- [#12644](https://github.com/moq-dev/moq/issues/12644)
