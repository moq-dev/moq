# [M] Profile and fix slow Windows/macOS Rust platform tests

## Goal

Profile and fix the underlying runtime bottlenecks in `platform / Windows` and `platform / macOS` Rust tests, measured at 652 s and 1,088 s in run 53228318200, so each suite approaches host core-utilization limits on a single runner before sharding or caching is considered.

Non-goals: weakening platform assertions, changing wire behavior, duplicating the strict-tests suite, or modifying MPEG-TS validation, which is tracked in [ci-parallel-ts-and-platform-test-speed.md](/quest/0.22.0/ci-parallel-ts-and-platform-test-speed.md).

## Plan

This follow-up was split from the MPEG-TS quest after measurement showed that macOS was unavailable for trustworthy profiling and the current Windows checkout did not reproduce the historical slow tail. It remains open until both hosts are measurable.

### Verified baseline

- GitHub Actions run [53228318200](https://github.com/moq-dev/moq/actions/runs/53228318200) measured the Windows test step at **652 s (10m52s)** and macOS at **1,088 s (18m08s)**.
- On the current `origin/main` Windows checkout, a cold `quest gate just rs windows-test` completed in **287 s**, followed by a warm run in **44.2 s**. This does not reproduce the historical slow tail, so it is not a basis for a code change.
- `host-load pick moq --platform macos --mode check` reported `mini` overloaded. No macOS local profile was recorded.

### Implementation

1. Pick an idle shared host with `host-load` and run `quest gate` there. Use `ssh windows` for the Windows checkout under `D:\src` and `ssh mini` for macOS. Do not profile while either host is overloaded.
2. Capture per-test wall time, CPU time, and peak resource use from `just rs windows-test` and `just rs macos-test`. Rank the slowest tests and identify whether real-time waits, debug builds, fixture rebuilds, or serial execution cause the tail.
3. Fix the measured root causes while keeping every assertion and test case. Verify cancellation and teardown on both hosts.
4. Report paired before/after wall time and CPU utilization for both suites, then run `just gh test`, `just gh check`, `just ci`, and the changed platform suites.

Public API: none. Wire: none.

## Related

- [moq's release checks take about 20 minutes](/quest/0.24/release-checks-fast.md) - downstream release-check wall-time goal
- [Parallelize MPEG-TS validation](/quest/0.22.0/ci-parallel-ts-and-platform-test-speed.md) - completed TS half of the original combined quest

## Hosts

- macos - `ssh mini`, only after `host-load` reports an idle host
- windows - `ssh windows`, with checkouts under `D:\src`
