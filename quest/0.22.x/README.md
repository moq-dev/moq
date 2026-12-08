# 0.22.x: additive features, scale, and hardening

## Goal

Patch-safe additive work for the `0.22` line (no public API breaks and no wire
changes): downstream additive features, scale, telemetry, peripherals, active
correctness, formal verification, fuzzing, simulation, UX quality, agent
guardrails, signal-only flake tracking (`interop-green` and `test-flakes-N`),
CI cost, recurring audits, and relay/transport performance.

## Plan

Runs after `0` (release blockers) and `0.22.0` (bug fixes and release ports)
while `version.json` `phase = "additive"`, shipping on demand in `0.22.x` patch
releases without breaking downstream consumers.

Place a quest here when it makes no public API break and no wire change (as
[Releases](/RELEASE.md#releases) defines them), is additive or hardening work
rather than a shipped-code bug fix (which belongs in
[0.22.0](/quest/0.22.0/README.md)), and has no `Required` prerequisite in a
later milestone. Retire this milestone with `quest rm` once empty after `0.23`
publishes.
