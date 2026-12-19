# [M] Complete native playout backlog, transitions, and click fixtures

## Goal

Finish the remaining native Rust audio playout correctness and perceptual checks in `rs/moq-audio` without changing public APIs or wire formats.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` + `/quest-advice`), with the
2026-12-18 maintainer decision to land the completed first half separately and
carry the remaining half here:
- ✅ Merge native correctness, click ramps, and demonstrated backlog/missing-group
  fixes into one coordinated workstream while deferring generic cross-crate
  parity APIs (rejected: adding post-construction continuation APIs on
  `decode::Consumer`, which uses its estimator before subscribing at
  `decode/consumer.rs:345-354`).
- ✅ Keep `libopus` 100 ms PLC and update `doc/concept/audio-jitter.md`, fading
  **only at an actual transition into residual silence** rather than an
  unconditional cutoff fade at 100 ms (since 5×20 ms packets can resume
  directly into real audio while a 60 ms packet can leave a remainder before
  100 ms).

- Separate arrival observation (`delay + 2s`) from the playback missing-group deadline in `playout.rs` so one missing group does not stall native playback for the observation window.
- Reuse native `Backpressure` to bound decoded PCM independently of encoded reach, filter stale join backlog trailing the shared clock past `stretch`, and populate frame duration at the observation point for CMAF, Opus TOC, and codec-constant paths.
- Skip excess comfort-noise cushion when a behind-clock resume reaches declared content, and fix the one-sample hole-fill loop in `playout.rs`.
- Add causal rate-scaled de-click ramps and crossfades for general transitions that remain uncovered, including underrun/refill, clock lead and snap, comfort-noise entry and exit, media holes, and sink removal. Preserve comfort-noise state across registration rebuilds and carry hole boundaries through rendering so stretch history and comfort noise exclude them.
- Enable zero-click assertions on controlled Rust fixtures using the existing detector, checked against native audio-quality rows.

Already completed and intentionally excluded here are ring arithmetic, startup PCM and pre-roll, device clock and delay handling, conversion latency, sink startup frames, and Opus concealment behavior.

The settled non-goals remain changing the default playout stretch, changing the public `Sink::write` signature, automatically restarting rerouted `DeviceChanged` streams, adding generic cross-crate native-parity APIs, and exposing native playout through FFI or mobile bindings.

Public API: none. Wire: none.

## Related

- [Fix shared sync clock deadband, underflow clamping, and active-audio rise easing](/quest/0.22.0/audio-playout-fixes/sync-clock.md) - shared sync consumer
- [Enforce the A/V bufferbloat budgets and the native pulse rows](/quest/0.22.0/audio-bufferbloat-av.md) - native `pulse` audio-quality enforcement
- [Extract reusable rs/moq-watch synced player crate](/quest/0.22.x/media-transport-bench/watch-crate.md) - FFI/mobile playout exposure
