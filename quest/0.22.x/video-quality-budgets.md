# [XS] Video quality: re-measure scheduled ARM budgets and confirm private corpus probe

## Goal

Once the video quality harness
([moq-dev/moq#10782](https://github.com/moq-dev/moq/pull/10782), merged
2026-12-07) completes seven scheduled runs on `main`, confirm the private R2
corpus probe passed on `main` and replace the provisional x86_64
`ubuntu-24.04-arm` budgets in `test/video-quality/budgets.json` with budgets
measured from the ARM artifacts.

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10789](https://github.com/moq-dev/moq/issues/10789)): ✅ track the
post-merge ARM budget re-measurement and private corpus probe confirmation as a
child of `quest/m3/video-quality/` requiring `harness.md`. Since then the
harness merged and new quests go straight into versioned milestones, so this
sits in `0.22.x-later` (the milestone the [video quality](/quest/m3/video-quality/README.md)
epic is slated for) with no `Required`.

Guidance (once seven scheduled runs complete on `main`):

- Confirm the first scheduled run on `main` passed its `Read the private
  corpus` step (`probe.txt` from `corpus-private-moq-dev` through the `corpus`
  Environment).
- Download each run's `video-quality-run` artifact
  (`gh run download <id> -n video-quality-run`) and re-measure with
  `just test video-quality --measure <summary.json>... --host ubuntu-24.04-arm`,
  updating the note in `test/video-quality/budgets.json` with the run ids.
- If any row differs from the provisional x86_64 measurement, record which rows
  moved (OpenH264 and VMAF's integer features are expected to be bit-exact
  across architectures, so any shift points at the `zoom` clip's floating-point
  FFmpeg source or the bicubic upscale).

Public API: none. Wire: none.

## Waiting

- ci: seven scheduled `Video quality` runs on `main` since [moq-dev/moq#10782](https://github.com/moq-dev/moq/pull/10782) merged (2026-12-07). Check with `gh run list --branch main --event schedule --limit 100` for `nightly.yml`'s runs titled `Nightly (weekly)` and the retired `weekly.yml`'s, and include retained pre-split runs from `nightly.yml`. Verify seven runs include `Video quality` and its `video-quality-run` artifact.

## Related

- [Video quality](/quest/m3/video-quality/README.md) - the epic whose harness these budgets gate

## Closes

- [#10789](https://github.com/moq-dev/moq/issues/10789)
