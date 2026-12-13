# [M] Fix TS long recovery export Lag panic and missing failure-artifact path

## Goal

Scheduled `TS` (`ts.yml`, a release-check member) passes its `TS long recovery` step (`moq-mux::container::ts::recovery_test::long_faults_hold_their_latency`) without panicking with `export error: Lag`, and `ts.yml`'s `Upload failure artifacts` step does not fail with a missing path when a Rust test fails before creating `/home/runner/work/_temp/moq-test-runs`.

## Plan

Evidence from consecutive scheduled `TS` runs (latest [49041014884](https://github.com/moq-dev/moq/actions/runs/49041014884) on 2026-12-12, plus `48910132545`, `48686206360`, `48425923218`):

```
FAIL [   4.182s] (1/1) moq-mux container::ts::recovery_test::long_faults_hold_their_latency
thread 'container::ts::recovery_test::long_faults_hold_their_latency' panicked at
  rs/moq-mux/src/container/ts/recovery_test.rs:1025:32:
  export error: Lag
```

Also inspect the earlier step warnings in the same run (`continuity: FAIL 470 CC error(s)`, `tstd: FAIL PID 257 B overflow x13391`) to verify whether they share a root cause or are separate.

Steps:
- Reproduce locally with `just rs ts-recovery` (which selects the `#[ignore]`d `long_faults_hold_their_latency` test, matching `ts.yml`).
- Pin the culprit commit via `git bisect` or `ts.yml` run history, root-cause why the TS exporter returns `Lag` during long fault recovery (without loosening bounds, adding sleeps, or masking `Lag`), and verify the fix passes reliably.
- Fix `.github/workflows/ts.yml`'s `Upload failure artifacts` step so a failure in a step that writes no files under `${{ runner.temp }}/moq-test-runs` does not mask the real failure with `No files were found` (`if-no-files-found: ignore` or ensure the step only runs when artifacts exist).

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [Congestion recovery and evidence capture](https://github.com/moq-dev/moq/pull/11509) owns the jitter fix. Verify `just rs ts-recovery` with that fix before completing this quest.

## Related

- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - tracks all release-check Nightly members staying green
