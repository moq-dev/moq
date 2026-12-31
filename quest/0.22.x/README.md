# 0.22.x: additive features, scale, and hardening

## Goal

Patch-safe additive work for the `0.22` line (no public API breaks and no
frozen wire changes; strictly additive, opt-in default-off unpublished `-wip`
wire foundations such as the Rust `kixel-00-wip` MVP may land here): downstream
additive features, scale, telemetry, peripherals, remaining hardening, parser
fuzzing, secondary verification waves (`kla-non-core`, `kuic-cc-sim`,
`ts-verify`), video quality, agent guardrails, and
relay/transport performance (core verification proofs and sim/replay/soak/TSan
hardening promoted to [0.22.0](/quest/0.22.0/README.md) on 2026-12-12).

## Plan

Runs after `0` (release blockers) and `0.22.0` (bug fixes, development
velocity, prioritized core verification, and release ports) while
`version.json` `phase = "additive"`, shipping on demand in `0.22.x` patch
releases without breaking downstream consumers. By exception (2026-12-31),
[relay-peer-fingerprint-pinning](/quest/0.22.x/relay-peer-fingerprint-pinning.md)
runs during `breaking` and ships with the next cut from `main`.

Place a quest here when it makes no public API break and no frozen wire change
(as [Releases](/RELEASE.md#releases) defines them; opt-in default-off
unpublished `-wip` wire foundations that leave default `0.22` peers unchanged
are allowed), is additive or secondary hardening work rather than a
shipped-code bug fix, development-velocity improvement, or prioritized core
verification quest (which belong in [0.22.0](/quest/0.22.0/README.md)), and has
no `Required` prerequisite in a later milestone. Retire this milestone with
`quest rm` once empty after `0.23` publishes.
