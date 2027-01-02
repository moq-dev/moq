# [S] Apply connection bandwidth changes arriving during a viewport turn in moq-watch

## Goal

Ensure `rs/moq-watch` applies connection bandwidth changes that arrive during an in-flight `Switch::Turn` once the turn ends, fails, or is abandoned (without mistaking a turn's own viewer-ceiling reduction on a healthy link for connection congestion), and lock in deterministic mocked-clock tests in `rs/moq-watch` plus parity verification in `@moq/watch`.

Non-goals: backporting to `origin/release` (`Switch::Turn` is not on the `0.22.x` release branch); weakening ABR upgrade backoff; changing public `moq-watch` or `@moq/watch` APIs or wire formats.

## Plan

Imported 2027-01-01 from [#15228](https://github.com/moq-dev/moq/issues/15228) (discovered while writing `an_abandoned_turn_does_not_back_off` in merged [#15191](https://github.com/moq-dev/moq/pull/15191) at `ff040e014b`; pre-existing in `Switch::Turn` handling, not caused by `#15191`).

### Verified baseline on `main`

- `rs/moq-watch/src/media.rs:882-899`: computes `ceiling` via `arrange(..., self.inputs.read().viewport, ...)` and `crate::select::ceiling(&arranged, claiming_video, audio_rate)`, calls `bandwidth.claim(ceiling)`, and emits `Event::Grant(bandwidth.grant())`.
- `rs/moq-watch/src/media.rs:902-925`: updates `previous = budget; budget = bandwidth.budget(audio_rate);` and evaluates ABR selection only when `evaluate && steerable`. While `Switch::Turn` is active, `video.steerable()` (`rs/moq-watch/src/playback.rs:226-232`) is `false` (and `match video.switching()` at `rs/moq-watch/src/media.rs:970-1025` falls through `_ => {}` for `Some(Switch::Turn)`). Because `budget` was already overwritten, once `Switch::Turn` exits (`video.give_up()` at `:701` or `:1068`, `video_outcome.give_up(&mut video)` at `:509` or `:1100`, or turn completion at `:420-500`), `budget == previous` and `reevaluate` is `false`, so the player stays on an over-budget rendition until another grant change arrives.
- `rs/moq-watch/src/select.rs:342-419` (`Bandwidth::claim`, `Bandwidth::grant`, `Bandwidth::budget`, `Bandwidth::poll_changed`) and `:426-433` (`ceiling`).
- `rs/moq-watch/src/player/test.rs:933-975` (`an_abandoned_turn_does_not_back_off`): currently asserts `playing("high")` at `:961` on a 1 Mbps grant after turning back to landscape, then drops the grant to 900 kbps at `:962` to trigger `playing("low")`.
- `js/watch/src/video/source.ts:448-578` (`#runSelected`, `#runCeiling`), `js/watch/src/video/selection.ts`, `js/watch/src/viewer.ts` (`holdViewer`), and `js/watch/src/player.ts:492-596`: `@moq/watch` parity surface.

### State-machine design options

Simply replaying `budget != previous` after a turn is wrong: turning to a portrait rendition with a lower bitrate also lowers the viewer's own `ceiling`, which lowers the grant on a healthy link; if the portrait rendition then fails to open, blindly re-evaluating against that shrunk grant would falsely downgrade a healthy viewer to `low`. Evaluate and pick the cleanest of these two state-machine designs:

1. **Preferred (preserve running-rendition headroom in claimed ceiling + reevaluate on turn exit):**
   - For as long as `video.running()` is downloading (both while `Switch::Turn` is opening and after a failed turn while the previous rendition remains playing on screen), keep the claimed `ceiling` covering `max(running_rendition_need, target_viewport_ceiling)` (at least `running_bitrate + audio_rate` so `budget.fits(running_bitrate, true)` stays true on a healthy link, verifying compatibility with existing `Event::Grant` and `ceiling` tests in `rs/moq-watch/src/select.rs:703-759` and `rs/moq-watch/src/player/test.rs`), and set `reevaluate = true` on every `Switch::Turn` exit (`video.give_up()`, failed opening, empty candidates, or turn completion).
   - Because the claim continues to cover the currently playing rendition even after a failed turn (until a replacement actually replaces it or playback stops), a healthy link's grant never drops below `running`, keeping `running` ranked ahead of lower opposed rungs (`[tall, high, low]` instead of `[tall, low, high]`) so re-evaluation cannot falsely downgrade to `low`; meanwhile a genuine connection drop lowers the grant and is immediately applied when the turn exits.
2. **Alternative (separate external connection-grant changes from claim resizes):**
   - Track external connection-grant updates arriving via `bandwidth.poll_changed` (`rs/moq-watch/src/media.rs:674`, `rs/moq-watch/src/select.rs:404-419`) separately from claim-resize updates in `bandwidth.claim` (`:342-383`), latching a pending external grant change (or grant epoch) during `Switch::Turn` and setting `reevaluate = true` when the turn ends only when an external change occurred (or after the restored ceiling's grant is observed).

### Implementation and verification steps

1. **Fix `Switch::Turn` bandwidth handling in `rs/moq-watch`:**
   - Implement the chosen design in `rs/moq-watch/src/media.rs` (and `rs/moq-watch/src/select.rs` if needed), ensuring every `Switch::Turn` exit path (abandoned on viewport reversal, opening returns `None`, empty candidates, and turn completion) converges without waiting for a second grant change and without charging ABR backoff on healthy failed/abandoned turns.
2. **Update and expand mocked-clock tests in `rs/moq-watch/src/player/test.rs`:**
   - Update `an_abandoned_turn_does_not_back_off` (`rs/moq-watch/src/player/test.rs:933-975`), keeping its backoff-invariance assertion intact while fixing the over-budget expectation (down-switching to `low` immediately upon turning back under the 1 Mbps grant, removing the artificial 900 kbps second drop).
   - Add deterministic mocked-clock tests covering:
     - (a) grant drop during `Switch::Turn` + turn abandoned -> immediate down-switch without a second grant change,
     - (b) healthy link + portrait rendition fails to open -> stays on `high` (no false downgrade from the turn's ceiling),
     - (c) grant rise during `Switch::Turn` + turn abandoned -> re-evaluates and upgrades promptly (respecting backoff), and
     - (d) grant drop during `Switch::Turn` + turn completes -> settles on the affordable portrait rung without waiting for another grant event.
3. **Verify `@moq/watch` parity:**
   - Add tests in `js/watch/src/video/source.test.ts` / `js/watch/src/player.test.ts` covering both congested abandoned turn and healthy failed turn, and update `js/watch/src/video/source.ts` / `js/watch/src/player.ts` if `@moq/watch` reproduces either bug.
4. **Verify:**
   - Run `just rs fast moq-watch`, `just js fast watch`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15228](https://github.com/moq-dev/moq/issues/15228)
