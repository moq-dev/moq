# [M] Restore kuic bandwidth probe deadline budget beside CUBIC

## Goal

`tests::probe::competing_cubic` (`rs/kuic/src/tests/probe.rs:1276`) and every other `rs/kuic` bandwidth-probe scenario pass their existing deadline (`LATE = 0.005`), overhead, delay, and fairness budgets in `just rs quic-sim`.

Non-goals: loosening `LATE = 0.005`, changing `COMPETING_SEEDS` or seed counts, disabling `competing_cubic`, or changing public API or wire formats.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12060](https://github.com/moq-dev/moq/issues/12060). Placed in `0` because `rs quic-sim` is a release-check member (per [release-checks](/quest/0.22.0/ci/release-checks.md)) and is actively red in 2026-12-15 Nightly ([run 49451109588](https://github.com/moq-dev/moq/actions/runs/49451109588)).

Observed failure: across the 32 seeds of `tests::probe::competing_cubic`, probing averaged 561.9375 late frames vs 553.34375 without a target (+8.59 frames, exceeding the 4.5-frame `0.5%` allowance of 900 frames). Seed 1 alone jumped from 351 to 535 late frames; every seed produced identical counts across both the merge base (`6eb376dca0`) and [moq-dev/moq#11783](https://github.com/moq-dev/moq/pull/11783).

Approach:

1. **Reproduce**: run `just rs quic-sim` (release profile with debug assertions and overflow checks) and confirm `tests::probe::competing_cubic` reproduces the exact 561.9375 vs 553.34375 late-frame regression and seed 1's 351 -> 535 jump.
2. **Bisect and trace**: bisect `main` to identify the regressing commit/PR (for `## Caused by`) and trace seed 1 to pinpoint where queue occupancy, congestion window/pacing, and media delivery first diverge once probing starts beside CUBIC.
3. **Fix root cause**: fix the measured cause in `rs/kuic` / `kongest` without loosening `LATE`, seeds, or probe overhead/delay/fairness budgets.
4. **Verify**: confirm `tests::probe::competing_cubic` and all other `just rs quic-sim` probe scenarios pass, and check `just bench-kuic count` per `rs/kuic/AGENTS.md`.

Public API: none. Wire: none.

## Closes

- [#12060](https://github.com/moq-dev/moq/issues/12060)

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - includes `rs quic-sim` as a release-gating suite
