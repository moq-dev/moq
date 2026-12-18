# [S] Fix Tests (rs tsan relay) 10 s loopback timeouts on Nightly

## Goal

`Tests (rs tsan relay)` passes reliably on Nightly without spurious 10 s loopback timeouts while keeping real deadlock detection intact.

Non-goals: moving `rs tsan relay` to a larger hosted runner, weakening test deadlines, adding retries, or disabling loopback drills under TSan.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12367](https://github.com/moq-dev/moq/issues/12367)): ✅ reproduce `Tests (rs tsan relay)` 10 s loopback deadline timeouts under TSan on a 4-vCPU-constrained Linux environment and fix at the root cause (e.g. capping nextest concurrency for `rs tsan relay` in `sh/rs/tsan.sh` without weakening test deadlines) (rejected: moving to a larger runner, Close).

Placed in `0` because `Tests (rs tsan relay)` is a Nightly release-check member (added in [moq-dev/moq#11918](https://github.com/moq-dev/moq/pull/11918)). On its first Nightly run ([49861876376](https://github.com/moq-dev/moq/actions/runs/49861876376/job/153648599063)), 400/606 tests passed in ~20 s, then all 4 concurrent loopback tests (`cluster::tests::closing_a_cluster_closes_its_lan_dials` and three `drills::*::loopback` tests) stalled for ~38 s and failed together with 10 s `Elapsed` deadlines and 0 TSan reports, while `::simulated` drills passed.

Approach:
- Reproduce `bash sh/rs/tsan.sh relay` on an x86-64 Linux host pinned to 4 vCPUs (using `taskset`, never loading host CPU) to distinguish a true cross-process hang from TSan CPU/memory oversubscription across concurrent nextest test processes (each spawning multi-relay loopback setups under TSan's ~5-10x slowdown and shadow-memory footprint).
- Fix the demonstrated root cause: if oversubscription, cap nextest test threads / concurrency for the `relay` lane in `sh/rs/tsan.sh` (or isolate heavy multi-relay loopback tests via `.config/nextest.toml` test groups without loosening test deadlines); if a real hang/contention bug surfaces, fix it in `moq-relay` / drill setup.
- Verify repeated runs of `bash sh/rs/tsan.sh relay` under the 4-vCPU pin pass cleanly with zero timeouts and zero TSan reports.

Public API: none. Wire: none.

## Hosts

- linux - `sh/rs/tsan.sh` is Linux x86_64 TSan
- x86_64 - reproduces the hosted x86_64 TSan runner behavior

## Closes

- [#12367](https://github.com/moq-dev/moq/issues/12367)

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - includes `Tests (rs tsan relay)` as a release-gating member
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - Nightly triage that reported this failure
