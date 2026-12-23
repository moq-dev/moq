# [XS] Make 0.22.x telemetry fields required in @moq/watch, @moq/publish, and @moq/room

## Goal

At `0.23`, `@moq/watch` `Audio.DecoderOutput.{jitter,blocked}`, `PlayerOutput.{state,quality}`, `<moq-watch>` `out.{state,quality}`, `@moq/publish` `BroadcastOutput.renditions`, and `@moq/room` `LocalInput.{stats,probe,sample}` are required fields with updated API snapshots and migration notes, so callers can read them without checking for `undefined`.

Non-goals: making `LocalProps` constructor options required (`Inputs<LocalInput>` keeps them optional), changing wire formats, or keeping `LocalInput.echoPath` (deprecated in `0.22.0` and replaced by required `LocalInput.feedbackPath` in [feedback-publish.md](/quest/0.23/feedback-publish.md)).

## Plan

Imported 2026-12-17 from [moq-dev/moq#12303](https://github.com/moq-dev/moq/issues/12303). Mirrors [js-route-info-incarnation-required](/quest/0.23/js-route-info-incarnation-required.md).

[moq-dev/moq#12296](https://github.com/moq-dev/moq/pull/12296) added these fields as optional under `phase = "additive"` so `just api-diff --deny` stayed green for structural implementations. `LocalInput.echoPath` is intentionally excluded here because [feedback-publish.md](/quest/0.23/feedback-publish.md) replaces it with required `LocalInput.feedbackPath`.

Approach:
- `js/watch/src/audio/decoder.ts`: drop `?` and the "optional for existing implementations" note from `DecoderOutput.jitter` and `DecoderOutput.blocked` (once [audio-blocked](/quest/0.22.x/watch-playback-state/audio-blocked.md) lands).
- `js/watch/src/player.ts` and `js/watch/src/element.ts`: drop `?` from `PlayerOutput.{state,quality}` and `<moq-watch>` `out.{state,quality}` (once [player-state](/quest/0.22.x/watch-playback-state/player-state.md) and [player-quality](/quest/0.22.x/watch-playback-state/player-quality.md) land).
- `js/publish/src/broadcast.ts:142`: drop `?` and the "optional for existing implementations" note from `BroadcastOutput.renditions`.
- `js/room/src/local.ts:23-27`: drop `?` from `LocalInput.{stats,probe,sample}` (keeping `LocalProps` optional via `Inputs<LocalInput>`).
- Remove the `defined(decoder.out.jitter)` wrapper in `js/watch/src/audio/decoder.test.ts:2129`, any optional guards on `blocked`/`state`/`quality`, and the `if (!renditions)` guard in `js/publish/src/broadcast.test.ts:271`.
- Regenerate API snapshots (`js/watch/api/index.api.md`, `js/watch/api/element.api.md`, `js/publish/api/index.api.md`, `js/room/api/index.api.md`) via `just js fix`.
- Mark the PR title with `!` and document the migration for custom structural `DecoderOutput`, `PlayerOutput`, `<moq-watch>` `out`, `BroadcastOutput`, and `LocalInput` objects in the PR's `## Impact` section (for `MIGRATE.md` assembly at the `0.23` cut per `RELEASE.md` and `sh/migrate.sh`; do not edit published `MIGRATE.md` files directly).

Public API: `@moq/watch` `Audio.DecoderOutput.{jitter,blocked}`, `PlayerOutput.{state,quality}`, `<moq-watch>` `out.{state,quality}`, `@moq/publish` `BroadcastOutput.renditions`, and `@moq/room` `LocalInput.{stats,probe,sample}` become required (breaking for custom structural implementations). Wire: none.

## Closes

- [#12303](https://github.com/moq-dev/moq/issues/12303)

## Related

- [Replace .echo broadcasts with feedback over LISTEN/PUBLISH](/quest/0.23/feedback-publish.md) - replaces `LocalInput.echoPath` with required `LocalInput.feedbackPath`
