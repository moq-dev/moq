# [M] Bounded automatic playback delay in Rust and CLI

## Goal

`moq-watch` and `moq play` keep adapting playback delay automatically while
clamping the final shared playout delay within optional minimum and maximum
bounds, without changing the normative jitter estimator or breaking `0.22`
published APIs.

Boundaries and non-goals:

- Keep `version.json` `phase = "additive"` (`just api-diff --deny` passes) and
  make zero wire changes.
- Keep `rs/moq-mux/src/estimate.rs` bit-identical to
  `doc/concept/audio-jitter/SPEC.md` and its conformance corpus: apply bounds
  to the final shared delay, not inside the per-track estimator.
- Do not widen `@moq/watch`'s published `Delay` union here (that breaks
  `js/watch/api/index.api.md` under `just api-diff --deny` and lives in
  [js-watch-bounded-auto-delay](/quest/0.23/js-watch-bounded-auto-delay.md)).
- `--lookahead` already shipped inline in
  [moq-dev/moq#13826](https://github.com/moq-dev/moq/pull/13826).

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of
[moq-dev/moq#13803](https://github.com/moq-dev/moq/issues/13803)):

- ✅ Bounded automatic delay using `Delay::Auto { min, max }` in Rust and an
  object form in JS (with `--lookahead` shipped inline in `#13826`) (rejected:
  max-only cap, or closing bounded auto delay).

### Precedence and clamping rules

Apply `min` and `max` once, on the **final shared delay** produced by the
playout clock (`moq_mux::sync::Producer`), never inside
`rs/moq-mux/src/estimate.rs`:

1. Each track's `Target` (`rs/moq-mux/src/estimate.rs:54-59`) runs unchanged
   with `Mode::Auto(Duration::ZERO)` and its publisher-advertised catalog
   `jitter` floor and codec frame duration.
2. Tracks continue reporting their network jitter, catalog `delay`, output
   latency, and inter-track offset to `moq_mux::sync::Producer`.
3. The shared clock computes the uncapped delay across live tracks (capped at
   `DELAY_MAX`), then clamps it with the configured bounds:
   - `min` (`Some(floor)`): floors the final shared delay (`delay = delay.max(floor)`),
     so clean links still hold at least `min`.
   - `max` (`Some(cap)`): caps the final shared delay (`delay = delay.min(cap)`).
     `max` takes precedence over the estimator's measured target, the
     publisher's advertised catalog `jitter` floor, catalog `delay`, and
     inferred inter-track offset: when `max` is below the publisher's
     advertised jitter, playback stays capped at `max` and media arriving late
     for that capped schedule is trimmed/skipped rather than growing delay past
     `max`.
   - On `Output::Speaker`, hardware `output_latency` (and `MIN_LATENCY`) still
     physically constrains the audio sink (`rs/moq-audio/src/playout.rs:384-390`),
     so the speaker cannot sound earlier than its own hardware latency while
     the shared schedule and subscription budgets still follow `max`.
   - Validation rejects `min > max`, `min > DELAY_MAX`, or `max > DELAY_MAX`
     loudly at config/CLI validation time.

### 1. Shared clock bounds (`rs/moq-mux/src/sync.rs`)

- Add an additive builder method on `moq_mux::sync::Producer` (matching
  `Producer::with_lookahead` at `rs/moq-mux/src/sync.rs:682-686`), e.g.
  `pub fn with_bounds(mut self, min: Option<Duration>, max: Option<Duration>) -> Self`,
  persisting the bounds across `Producer::reset`.
- Clamp `State::delay(&self)` (`rs/moq-mux/src/sync.rs:277-298`) with
  `min` and `max` (and cap `State::network(&self)` at `max` when set so
  anchor-follow's `half = self.network() / 2` stays coherent with the capped
  delay).
- Leave `rs/moq-mux/src/estimate.rs` untouched.

### 2. Rust player (`rs/moq-watch/`)

`moq-watch` on crates.io is only a `0.0.0` placeholder, so its `Delay` enum is
free to change during `phase = "additive"`:

- **`rs/moq-watch/src/player.rs:28-36`**: change `Delay::Auto` to
  `Delay::Auto { min: Option<Duration>, max: Option<Duration> }`, with
  `impl Default for Delay` returning `Delay::Auto { min: None, max: None }`.
- **`rs/moq-watch/src/player.rs:94-135`**:
  - Update helpers (`fixed_delay`, `is_auto`, `min_delay`, `max_bound`, and
    `max_delay`):
    - Under `Delay::Auto { max: None, .. }`, keep `max_delay()` at
      `REACH.max(self.lookahead)` (`rs/moq-watch/src/player.rs:20, 102-107`).
    - Under `Delay::Auto { max: Some(cap), .. }`, set `max_delay()` to
      `cap.saturating_add(self.stretch.max(self.lookahead))` (matching
      `Delay::Fixed(delay)` so `cap` stays validated `<= DELAY_MAX` while a
      larger `lookahead`, such as 30 s, is not truncated to `DELAY_MAX` in the
      audio subscription budget, and stalled groups skip promptly once past the
      capped playout plus stretch/lookahead budget instead of waiting `REACH`).
  - In `Config::validate()`, reject `min > max` and any `min` or `max` above
    `moq_mux::container::DELAY_MAX`.
- **`rs/moq-watch/src/player.rs:456-457` and `rs/moq-watch/src/media.rs:114, 351-352, 476, 917-935, 1011-1015`**:
  - Construct `moq_mux::sync::Producer::new(initial).with_lookahead(config.lookahead).with_bounds(min, max)`
    where `initial` is `fixed.or(min).unwrap_or_default()`, and pass the same
    initial delay into `presentation.reset(...)`.
  - Pass `min_delay` into `AudioPlayback.latency` (`media.rs:476`) and
    `open_audio`'s `decode.delay.min` (`media.rs:1012`).
  - In `open_video` (`media.rs:917-935`) and video playback (`media.rs:351-352`),
    clamp the initial playout target with `min`/`max`, and when `max` is set
    cap video's staleness budget to `max + lookahead` so frames past the capped
    schedule are dropped instead of buffered indefinitely.
  - Keep `Demand::hold` (`media.rs:1376`) feeding catalog `delay` under
    `Delay::Auto`, letting the shared clock's final `max` clamp govern the
    combined delay.

### 3. CLI (`rs/moq-cli/src/play/args.rs`)

- Add additive flags `--delay-min <DURATION>` and `--delay-max <DURATION>`
  alongside `--delay <auto|DURATION>` (`rs/moq-cli/src/play/args.rs:15-21, 71-76`),
  avoiding delimiter-encoded syntax inside `--delay` per `AGENTS.md`.
- In `Args::validate()` (`rs/moq-cli/src/play/args.rs:212-250`):
  - Refuse `--delay-min` or `--delay-max` when `--delay` is a fixed duration.
  - Refuse `--delay-min > --delay-max` and either bound above `DELAY_MAX`.
- In `Args::config()`, map `--delay auto` + `--delay-min` / `--delay-max` to
  `moq_watch::Delay::Auto { min, max }`.

### 4. Tests and verification

- Unit tests in `rs/moq-mux/src/sync/test.rs` (or `sync.rs`) verifying `min`
  floor, `max` cap below a track's target/advertised jitter, and persistence
  across `Producer::reset`.
- Mock-clock tests in `rs/moq-watch/src/player/test.rs` covering:
  - `Delay::Auto { min: Some(..), max: None }` holds at least `min` on a clean
    link while still adapting upward under jitter.
  - `Delay::Auto { min: None, max: Some(cap) }` with `cap` below both measured
    jitter and publisher-advertised catalog `jitter` caps the shared delay at
    `cap` and trims/skips late media rather than growing delay past `cap`, while
    preserving a larger `lookahead` (e.g. 30 s) in `max_delay()` without
    truncating it to `DELAY_MAX`.
  - Validation errors for `min > max` and bounds `> DELAY_MAX`.
- CLI arg tests in `rs/moq-cli/src/play/args/test.rs` for `--delay-min`,
  `--delay-max`, fixed-delay conflict, `min > max`, and `> DELAY_MAX`.
- Run `just api-diff --deny` and `just ci`.

Public API: additive `moq_mux::sync::Producer::with_bounds`; `moq_watch::Delay::Auto { min, max }` (`moq-watch` is `0.0.0` placeholder on crates.io); additive `moq play --delay-min` and `--delay-max`. Wire: none.

## Related

- [Remove unnecessary cold-start and fixed-floor playout latency for pulled Output::Pcm](/quest/0.22.0/pcm-playout-latency.md) - touches the same `moq-watch` playout delay setup and `Output::Pcm` floor; runs first in `0.22.0`
- [Bounded automatic playback delay in @moq/watch](/quest/0.23/js-watch-bounded-auto-delay.md) - breaking JS `@moq/watch` counterpart that owns `## Closes` for `#13803`
