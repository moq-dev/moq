# [L] Out-of-process VST3 and CLAP audio plugin hosting

## Goal

`moq-audio` (or a companion host crate) runs third-party CLAP and VST3 audio plugins out of process inside a source's filter chain, isolating crashes and deadline misses: a block a plugin misses its deadline for passes through unfiltered, and a plugin that keeps missing or crashes is bypassed and reported as failed, without blocking or tearing down the audio bus.

Non-goals: built-in DSP filters and cross-source ducking (owned by [moq-audio filter chain](/quest/m3/audio-filters.md)).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ split third-party out-of-process VST3/CLAP plugin hosting out of [moq-audio filter chain](/quest/m3/audio-filters.md) into its own quest gated on a dedicated `/quest-plan` session (rejected: keeping plugin hosting bundled inside `audio-filters.md`; moving plugin hosting out of `moq-dev/moq` into `moq-dev/studio`).

Before implementation starts, settle in a dedicated `/quest-plan` session:
- Public API shape for plugin discovery, parameter/state persistence, and bypass/failure reporting.
- Out-of-process IPC transport, shared-memory audio ring, deadline budget, and crash recovery contract.
- Host crate choices and licensing boundaries (note `clack` covers CLAP only; VST3 needs its own ABI crate and SDK/license review).
- Packaging and CI testing strategy across Linux, macOS, and Windows.

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to settle the out-of-process plugin host IPC, VST3/CLAP crate choices, and public API before implementation starts (verify: Plan records the settled design and this wait is deleted).

## Related

- [moq-audio filter chain](/quest/m3/audio-filters.md) - built-in DSP filter chain and sidechain ducking this extends
