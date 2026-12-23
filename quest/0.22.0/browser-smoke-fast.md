# [S] Separate browser correctness smoke from repeated benchmark A/A controls

## Goal

`bench/browser/run.sh --smoke` runs single-build correctness smoke checks without bundling or executing redundant `aa` and `copy` benchmark controls, cutting the 42-minute weekly smoke job while keeping full A/A + copy controls intact for benchmark runs.

Non-goals: weakening correctness assertions or deleting A/A controls from non-smoke benchmark runs.

## Plan

Tracked in [moq-dev/moq#10259](https://github.com/moq-dev/moq/issues/10259).

Today `bench/browser/run.sh` forwards `--smoke` only to `driver.ts`, leaving all 7 `micro.ts` invocations running both `current` and `aa` (plus traced passes for `replay` and `resume-history`) and bundling `current,aa,copy`.

Steps:
- Audit `bench/browser/driver.ts` and `bench/browser/micro.ts` to confirm every correctness assertion (including `resume-history`'s retired-route check) runs cleanly on a single build without `aa`/`copy`.
- Forward `--smoke` into `micro.ts` and skip `aa`/`copy` bundling and redundant passes in smoke mode, preserving full controls when `--smoke` is absent.
- Record before/after smoke wall time.

Public API: none. Wire: none.

## Closes

- [#10259](https://github.com/moq-dev/moq/issues/10259)
