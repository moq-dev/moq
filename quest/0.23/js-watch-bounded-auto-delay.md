# [S] Bounded automatic playback delay in @moq/watch

## Goal

`@moq/watch` (`Player`, `Sync`, and `<moq-watch>`) accepts an object form on
`Delay` to hold automatic playback delay within optional `min` and `max`
bounds, matching `moq-watch`'s `Delay::Auto { min, max }` semantics without
modifying `@moq/hang`'s normative jitter estimator.

Boundaries and non-goals:

- Placed in `0.23` (`phase = "breaking"`) because widening the published
  `export type Delay = Duration | "auto" | "instant"` in
  `js/watch/api/index.api.md` (which also appears in output position on
  `Player.in.delay`, `Sync.in.delay`, and `<moq-watch>.delay`) is a breaking
  API change refused by `just api-diff --deny` (`sh/api-diff/breaks.awk`)
  during `phase = "additive"`.
- Make zero wire changes and keep `js/hang/src/container/jitter.ts`
  bit-identical to `doc/concept/audio-jitter/SPEC.md` and its conformance
  corpus.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of
[moq-dev/moq#13803](https://github.com/moq-dev/moq/issues/13803)):

- ✅ Bounded automatic delay using `Delay::Auto { min, max }` in Rust and an
  object form in JS (with `--lookahead` shipped inline in
  [moq-dev/moq#13826](https://github.com/moq-dev/moq/pull/13826)) (rejected:
  max-only cap, or closing bounded auto delay).

### 1. Public `Delay` type and clamping (`js/watch/src/sync.ts`)

- Widen `Delay` (`js/watch/src/sync.ts:20`):
  ```ts
  export type Delay = "instant" | "auto" | Duration | { min?: Duration; max?: Duration };
  ```
  Treating `{ min?: Duration; max?: Duration }` as automatic adaptation bounded
  by optional `min` and `max` (and `{}` equivalent to `"auto"`).
- Validate bounds loudly when invalid (`min > max`, `min > DELAY_MAX`, or
  `max > DELAY_MAX`) rather than silently swapping or clamping invalid inputs.
- In `Sync.#runDelay` (`js/watch/src/sync.ts:772-809`):
  - Recognize both `"auto"` and the `{ min?, max? }` object form as automatic
    mode (passing `auto = !dvr && isAuto` to `this.#clock.setDelay(...)`).
  - Leave each track's estimator (`js/hang/src/container/jitter.ts`) untouched;
    `Sync.#runDelay` takes the largest target across all tracks and applies
    bounds once on the **final shared delay** after folding all tracks'
    `parts.network`, `parts.extra`, and inter-track `offset`:
    - Floor at `min` when set (`delay = delay.max(min)`).
    - Cap at `max` (clamped by `DELAY_MAX`) when set
      (`delay = delay.min(cap)` and `network = network.min(cap)`).
  - **Conferencing A/V delay decoupling (folded from [#14141](https://github.com/moq-dev/moq/issues/14141))**:
    because `Sync.#runDelay` takes the largest target across tracks, setting
    `{ max }` caps the shared playout delay even when video stalls or requests
    a larger target, keeping audio delay within `max` while late video skips
    past the capped schedule without needing a separate per-track delay mode.
  - **Precedence when `max` is below publisher-advertised jitter**: `max` wins
    over the estimator's target, publisher-advertised catalog `jitter`, catalog
    `delay`, and inferred inter-track offset. `out.delay` is capped at `max`
    while `out.maxDelay` keeps its existing `delay + lookahead` contract
    (`capped_delay + lookahead`), so subscriptions and decoders drop/skip media
    past the capped playout schedule without truncating a configured lookahead.
  - Keep `#runInstant` and `#runMaxDelay` consistent with the object form.
- Update the remaining literal `"auto"` checks to treat the `{ min?, max? }`
  object form identically to `"auto"` (via a shared helper):
  - `js/watch/src/audio/decoder.ts:480, 825-839`: enable the wider observer
    subscription and `#observeMaxDelay` calculation for both `"auto"` and the
    object form so `{}` (and bounded auto) observes late audio arrivals
    identically to `"auto"`.
  - `js/watch/src/ui/components/latency.ts:38, 56`: reflect auto mode for the
    object form in the latency readout and preset state.

### 2. Custom element (`js/watch/src/element.ts`)

- Accept `{ min?: Duration; max?: Duration }` in the `delay` JS getter/setter
  (`js/watch/src/element.ts:762-770`) and validate bounds.
- Avoid encoding delimiter syntax inside the `delay` HTML attribute (per
  `AGENTS.md`); keep the `delay` attribute as `"auto" | "instant" | <duration>`
  and add optional `delay-min` and `delay-max` HTML attributes that compose
  with `delay="auto"` (or clear when switching to `"instant"` / fixed duration).
- Regenerate `js/watch/api/index.api.md` and `js/watch/api/element.api.md`, and
  mark the PR title breaking (`feat(watch)!: ...`) with a migration note for
  callers switching on `player.in.delay` / `sync.in.delay` / `el.delay`.

### 3. Tests and verification

- Add mocked-clock tests in `js/watch/src/sync.test.ts` covering:
  - `{ min }` holds at least `min` on a clean link and still rises under jitter.
  - `{ max }` below measured jitter and publisher-advertised catalog `jitter`
    caps `sync.out.delay` at `max` while preserving `sync.out.maxDelay` as
    `capped_delay + lookahead` (both with zero and nonzero `lookahead`).
  - Stalled/lagging video track beside healthy audio with `{ max }` set keeps
    audio playout delay within `max` while late video skips past the capped
    schedule.
  - `{ min, max }` clamps on both sides; invalid `min > max` or bounds above
    `DELAY_MAX` throw.
- Add audio decoder tests in `js/watch/src/audio/decoder.test.ts` verifying
  that `{}` (and bounded auto) opens the wider observer subscription and adapts
  to late audio arrivals identically to `"auto"`.
- Add element tests for `delay` property object assignment and `delay-min` /
  `delay-max` attributes.
- Run `just check` and `just ci`.

Public API: breaking widening of `@moq/watch` `Delay` (and `<moq-watch>` `delay` property / `delay-min` & `delay-max` attributes) in `0.23`. Wire: none.

## Closes

- [#13803](https://github.com/moq-dev/moq/issues/13803)

## Related

- [#14141](https://github.com/moq-dev/moq/issues/14141) - conferencing A/V delay decoupling folded into `{ max }` bound
- [Follow bandwidth grants by default in Opus encoders](/quest/0.22.x/adaptive-opus-bitrate.md) - sibling quest closing `#14141`
