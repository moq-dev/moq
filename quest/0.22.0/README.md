# 0.22.0: bug fixes, development velocity, and release ports

## Goal

Patch-safe bug fixes, regressions, development velocity (CI cost and latency,
local dev-loops, test pruning, signal-only flakes, and test-harness guardrails),
post-`0.22.0` release wrap-up, recurring on-demand cuts, and `release` backport
ports for the `0.22` line (no public API breaks and no wire changes).

## Plan

Runs first after `0` ahead of `0.22.x` additive work so velocity improvements,
shipped-code fixes, and backports land quickly without blocking `release` (only
`0` gates releases).

Decided 2026-12-10 (maintainer, `/quest-plan` backlog audit): ✅ place
development-velocity quests (`dev-loops`, `prune-tests`, `deny-host-wall`,
`ci-*`, `test-flakes-N`, `interop-green`) in `0.22.0` alongside shipped-code
fixes and release ports, moving non-bug docs/cleanups out to `0.22.x`
(rejected: adding a separate `0-velocity` milestone; leaving velocity behind
`0.22.0` in `0.22.x`).

Decided 2026-12-12 (maintainer, `/quest-plan` on prioritizing verification): ✅
promote the core verification wave (`formal-invariants/`, `send-credit-machine`,
`drill-sensitivity-coverage`, `sim-assertions`, `sim-adversarial-sweep`,
`sim-metamorphic-cache`, `cluster-fault-schedules`, `relay-soak`,
`audio-bufferbloat-av`, `watch-av-replay-gate`, `js-verify-bfs`, and
`tsan-ffi-media-relay`) into `0.22.0` ahead of `0.22.x` additive work, leaving
gateway/JS parser fuzzers and later verification waves (`kla-non-core`,
`kuic-cc-sim`, `ts-verify`, `video-quality`) in `0.22.x` (rejected: promoting
only 6 quests; leaving verification in `0.22.x`; promoting parser fuzzers too).

Place a quest here when it fixes a bug or regression in shipped code, improves
development velocity or test/CI confidence (including the prioritized core
verification wave above), wraps up the `0.22.0` cut, or ports
a fix onto `release`, makes no public API break and no wire change (as
[Releases](/RELEASE.md#releases) defines them), and has no `Required`
prerequisite in a later milestone. After the next breaking cut publishes and
moves the recurring on-demand cut into its successor fixes milestone (such as
`0.23.0/release/cut.md`), retire this milestone with `quest rm` once empty.
