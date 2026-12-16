# [S] Default moq-audio playout stretch to 200ms and capture encoding to on-demand

## Goal

`moq_audio::playout::Config::default()` enables 200ms time-stretching (`stretch = Duration::from_millis(200)`, matching `moq-cli play` and `@moq/watch`) and `moq_audio::encode::Capture::new(...)` enables `on_demand = true` (retaining raw PCM up to `max_age` and encoding only while subscribed, matching `moq-cli publish --audio demand` and `@moq/publish`'s `onDemand = "retain"`).

Non-goals: changing `moq-video` `encode::Capture::on_demand` (which closes camera hardware between viewers and adds warm-up latency), or removing either opt-out (`stretch = Duration::ZERO`, `on_demand = false`).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Flip both `moq_audio::playout::Config::stretch` to `200ms` and `moq_audio::encode::Capture::on_demand` to `true` (rejected: flipping only one; keeping both off).

Steps:
- `rs/moq-audio/src/playout.rs`: set `Config::default().stretch` to `Duration::from_millis(200)` (define a shared `DEFAULT_STRETCH` constant and reuse it from `rs/moq-cli/src/play/args.rs` if appropriate), keeping `Duration::ZERO` as the opt-out.
- `rs/moq-audio/src/encode/capture.rs`: set `Capture::new(...).on_demand` to `true`, updating its doc comment to describe `on_demand = false` as the opt-out for continuous encoding.
- Audit tests in `rs/moq-audio` (and callers like `moq-cli`) that rely on `stretch == 0` or `on_demand == false` and explicitly opt out where testing raw unstretched/continuous behavior.

Public API: default value changes only (no signature break). Wire: none.
