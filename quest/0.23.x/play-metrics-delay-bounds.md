# [S] Expose playout delay policy and speaker fallback floor in moq_watch::Player and moq play --metrics

## Goal

Expose the active playout delay policy and speaker fallback latency floor from `moq_watch::Player` and serialize them as an optional `schema.media.delay` object in both file and device/headless `moq play --metrics` NDJSON summaries without mirroring CLI flags or conflating decoder staleness budgets with playout bounds.

Non-goals:
- Do not read CLI `play::Args` directly inside `moq-cli` metrics builders; `moq_watch::Player` is the single source of truth for the configured delay policy and speaker fallback floor.
- Do not serialize `Config::max_delay()` (the decoder staleness budget / `REACH = 2s`) as the playout delay bound.
- Do not duplicate live per-sample `delay` or `outputLatency` measurements into `schema.media.delay`; `schema.media.delay` reports the immutable configured policy and speaker fallback floor (`MIN_LATENCY`, held until the audio device reports its own latency), while live device latency and effective playout delay remain on `sample` records.
- Do not break `moq_watch`'s public API or `moq --metrics` `schema.version = 1` (strictly additive).

## Plan

Decided 2026-12-31 (maintainer, `/quest-import` triage of [#15051](https://github.com/moq-dev/moq/issues/15051)): plan `[S]` in `0.23.x`, exposing the immutable `Delay` policy plus speaker `MIN_LATENCY` fallback floor on `moq_watch::Player` and emitting optional `schema.media.delay` (`{ mode, fixed?, min?, max?, floor? }`) in both `play/file.rs` and `play/metrics.rs` (rejected: implementing in the `0.23` breaking phase).

Verified state on `main`:
- `rs/moq-watch/src/player.rs:24-54,102-139,236-257,506-542` defines `Delay` (`Auto { min, max }` / `Fixed(Duration)`), `Config::delay` (noting that `Output::Speaker` holds at least `moq_audio::playout::MIN_LATENCY` until its device reports a latency, while pulled PCM has no floor), `Config::max_delay()` (decoder staleness budget using `REACH = 2s` for unbounded `Auto`), `#[non_exhaustive] pub struct Stats`, and `Player::new` (which moves `config` into `Media` without retaining the delay policy or speaker fallback floor on `Player`).
- `rs/moq-audio/src/playout.rs:389,451` applies `device.unwrap_or(MIN_LATENCY)` for speakers (so once the audio device reports its own latency, that device latency replaces `MIN_LATENCY`), and `rs/moq-watch/src/media.rs:1134-1147` maps `Output::Pcm` -> `Duration::ZERO` and `Output::Speaker` -> `moq_audio::playout::MIN_LATENCY` when flooring `decode.delay.max`.
- `rs/moq-cli/src/metrics.rs:61-73` defines `metrics::Media` without a `delay` field; `rs/moq-cli/src/play/file.rs:28,257-262` and `rs/moq-cli/src/play/metrics.rs:32-64,173-180,285-290` each build `metrics::Media` for file output and device/headless playback respectively.

Settled additive design:

- **Immutable delay policy and speaker fallback floor on `moq_watch::Player` (`rs/moq-watch/src/player.rs`, `rs/moq-watch/src/media.rs`)**:
  - Retain the immutable configured `Delay` policy (`Delay::Auto { min, max }` or `Delay::Fixed(Duration)`) and speaker fallback latency floor (`Duration::ZERO` for `Output::Pcm`, `moq_audio::playout::MIN_LATENCY` for `Output::Speaker`, matching `Config::delay`'s documented fallback held until the device reports a latency) on `moq_watch::Player` via a strictly additive getter (or additive field on `#[non_exhaustive] Stats`).
  - Document the floor clearly as the speaker's fallback floor before device latency is reported (not an unconditional runtime minimum when a device reports a lower or higher `outputLatency`), and share only the `Output` -> `Duration` helper with `rs/moq-watch/src/media.rs:1134-1147` without conflating `decode.delay.max` with playout bounds.
  - Never expose or serialize `Config::max_delay()` as the playout delay bound; preserve `max: None` when `Delay::Auto { max: None, .. }` is configured.

- **Optional `schema.media.delay` in `moq play --metrics` (`rs/moq-cli/src/metrics.rs`, `rs/moq-cli/src/play/file.rs`, `rs/moq-cli/src/play/metrics.rs`)**:
  - Add `#[serde(skip_serializing_if = "Option::is_none")] pub delay: Option<Delay>` to `metrics::Media` (`#[serde(rename_all = "camelCase")]`, durations in milliseconds via `metrics::ms()`).
  - Shape `metrics::Delay` as `{ mode: "auto" | "fixed", fixed?: f64, min?: f64, max?: f64, floor?: f64 }`:
    - `Delay::Fixed(d)` emits `mode: "fixed"` and `fixed: Some(ms(d))` (omitting `min` and `max`).
    - `Delay::Auto { min, max }` emits `mode: "auto"` with `min: min.map(ms)` and `max: max.map(ms)` (omitting `max` when `None`, never substituting `REACH`).
    - `floor` is emitted when nonzero (`50.0` for `Output::Speaker`'s `MIN_LATENCY` fallback before device latency is reported) and omitted when zero (pulled `Output::Pcm`).
  - Populate `schema.media.delay` from `player` in both `rs/moq-cli/src/play/file.rs` and `rs/moq-cli/src/play/metrics.rs`, never reading `play::Args` directly.

- **Tests, docs, and verification**:
  - Add unit and integration tests in `moq-watch` and `moq-cli` covering:
    - `fixed`, `auto` bounded (`min` + `max`), `auto` `min`-only, and `auto` unbounded (asserting `max` is omitted and not `REACH`),
    - speaker `MIN_LATENCY` fallback floor (`floor` present) vs pulled PCM (`floor` omitted),
    - both `play/file.rs` and `play/metrics.rs` NDJSON outputs.
  - Document `schema.media.delay` (including `floor`'s pre-device-report fallback semantics alongside per-sample `outputLatency`) in `doc/bin/cli/play.md`.
  - Run `just rs fast moq-watch`, `just rs fast moq-cli`, `just api-diff --deny`, `just check`, and `just ci`.

Public API: additive on moq_watch and moq --metrics schema.version = 1. Wire: none.

## Closes

- [#15051](https://github.com/moq-dev/moq/issues/15051)

## Related

- [Emit typed lifecycle and encoder telemetry in moq --metrics](/quest/0.23.x/cli-metrics-lifecycle-telemetry.md) - sibling additive `schema.version = 1` telemetry quest for `moq --metrics`
