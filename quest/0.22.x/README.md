# 0.22.x: additive features, scale, and hardening

## Goal

Patch-safe additive work for the `0.22` line (no public API breaks and no wire
changes): downstream additive features, scale, telemetry, peripherals,
remaining hardening, parser fuzzing, secondary verification waves
(`kla-non-core`, `kuic-cc-sim`, `ts-verify`), video quality, agent guardrails,
recurring audits, and relay/transport performance (core verification proofs and
sim/replay/soak/TSan hardening promoted to [0.22.0](/quest/0.22.0/README.md) on
2026-12-12).

## Plan

Runs after `0` (release blockers) and `0.22.0` (bug fixes, development
velocity, prioritized core verification, and release ports) while
`version.json` `phase = "additive"`, shipping on demand in `0.22.x` patch
releases without breaking downstream consumers.

Place a quest here when it makes no public API break and no wire change (as
[Releases](/RELEASE.md#releases) defines them), is additive or secondary
hardening work rather than a shipped-code bug fix, development-velocity
improvement, or prioritized core verification quest (which belong in
[0.22.0](/quest/0.22.0/README.md)), and has no `Required` prerequisite in a
later milestone. Retire this milestone with `quest rm` once empty after `0.23`
publishes.
