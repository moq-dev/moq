# Audio playout fixes

## Goal

Establish a rendered-audio listening baseline and post-render click detector,
fix the verified browser, native, and shared-clock audio playout bugs across
`@moq/watch`, `@moq/hang`, `moq-audio`, and `moq-mux`, and let real speech and
music listening decide whether further PLC or DSP work is warranted. Non-goals:
adopting `@meowdia/stray` in-place, duplicating PR #11914's browser sample-rate
conversion, breaking public APIs, or changing wire formats.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` + `/quest-advice`): ✅ adopt
**Replay-led hardening**: keep MoQ's NetEq-inspired JS and Rust core, organize
`0.22.0` into four coordinated workstreams (rendered-audio verification and
immediate listening baseline, shared clock conformance, browser playout, and
native playout), and defer speculative PLC prototyping, comfort-noise shaping,
music WSOLA tuning, and generic native-parity APIs until the listening baseline
shows real perceptual defects (rejected: 11-quest plan committing to DSP/PLC
and parity APIs before listening; replacing the playout core with `stray` or
Rust→WASM).

Public API: additive (`moq_mux::sync::Delay { network, extra }` and `Track::set_delay(Delay)` deprecating `set_target` in `sync-clock.md`). Wire: none.
