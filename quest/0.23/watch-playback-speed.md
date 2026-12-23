# [M] Variable playback speed for DVR in @moq/watch

## Goal

Support variable playback speed (rate scaling and keyframe skimming) in `@moq/watch` and `<moq-watch>` cleanly alongside `mode`, with `observedAttributes` and `controls.speed` wired up and no `0.22` additive shims.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ revert [moq-dev/moq#13124](https://github.com/moq-dev/moq/pull/13124) from `0.22.x` (tracked in [moq-dev/moq#13273](https://github.com/moq-dev/moq/pull/13273)) rather than landing new additive shims (`quest/0.23/js-022-additive-shims.md`) right before a patch cut, and re-land variable DVR playback speed cleanly in `0.23`.

- Restore and refine `#13124`'s keyframe skimmer, audio/sync rate scaling, `<moq-watch>` attribute/control integration, and tests cleanly on the `0.23` `@moq/watch` API.

Public API: `0.23` `@moq/watch` `Player` / `<moq-watch>` speed support. Wire: none.
