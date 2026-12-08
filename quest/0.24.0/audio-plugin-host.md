# [L] Out-of-process VST3 and CLAP audio plugin hosting

## Goal

`moq-audio` (or a companion host crate) runs third-party CLAP and VST3 audio plugins out of process inside a source's filter chain, isolating crashes and deadline misses so a failing plugin is bypassed and reported without blocking or tearing down the audio bus.

Non-goals: built-in DSP filters and cross-source ducking (owned by [moq-audio filter chain](/quest/m3/audio-filters.md)).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ split third-party out-of-process VST3/CLAP plugin hosting out of [moq-audio filter chain](/quest/m3/audio-filters.md) into its own quest gated on a dedicated `/quest-plan` session (rejected: keeping plugin hosting bundled inside `audio-filters.md`; moving plugin hosting out of `moq-dev/moq` into `moq-dev/studio`).

Note on prerequisite ordering: promote [moq-audio filter chain](/quest/m3/audio-filters.md) from `## Related` to `## Required` once `resplit-milestones` moves `audio-filters.md` out of legacy `m3` into `0.22.x` (`0.24.0` sorts before `m3` in `comparePaths`), so plugin hosting extends a settled built-in filter-chain seam.

Before implementation starts, settle in a dedicated `/quest-plan` session:
- Public API shape for plugin discovery, parameter/state persistence, and bypass/failure reporting, and whether plugins hook `capture::Producer` or `bus::Bus` (`rs/moq-audio/src/bus.rs`).
- Realtime-callback vs worker-thread IPC boundary (`rs/moq-audio/src/capture.rs` runs AEC on the realtime `cpal` callback, which cannot block on IPC), shared-memory audio ring, deadline budget, and crash recovery contract.
- Host crate choices and licensing boundaries (`clack` covers CLAP only; VST3 needs its own ABI crate and SDK/license review; keep `rs/moq-audio` default pure-Rust/feature-gated so `moq-ffi` stays lean).
- Packaging and CI testing strategy across Linux, macOS, and Windows (including shipping/spawning the companion host process).

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to settle the realtime-callback vs worker-thread IPC boundary, plugin hook point (`capture::Producer` vs `bus::Bus`), VST3/CLAP crate choices, and public API before implementation starts (verify: Plan records the settled design and this wait is deleted).

## Related

- [moq-audio filter chain](/quest/m3/audio-filters.md) - built-in DSP filter chain and sidechain ducking this extends (promote to `## Required` once `resplit-milestones` moves it to `0.22.x`)
