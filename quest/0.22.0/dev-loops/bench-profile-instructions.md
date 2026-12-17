# [S] Profile relay instructions within the host's perf limits

## Goal

`just bench-profile instructions` runs on standard `perf_event_paranoid=1` Linux hosts without requiring root `sysctl` changes and summarizes worker-sweep counters without blocking on inline symbolization, while preserving full raw `perf.data` attribution via opt-in `--inline` and continuing to reject lost-event, throttled, multiplexed, or unresolved captures.

Non-goals: weakening `lock` or `cpu` mode's capture/unwinding requirements, relaxing capture-integrity checks, or changing relay runtime behavior.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12043](https://github.com/moq-dev/moq/issues/12043).

Context: during [the relay track-lock baseline](https://github.com/moq-dev/moq/pull/11546) on 64-core aarch64 Linux with `perf_event_paranoid=1`, `bench/profile.py:require` refused to run because it hardcoded `paranoid != -1`. Running `perf record -m 64` manually succeeded at 2, 8, and 16 workers with kernel samples, while `perf script --inline` was still running after 90 s on a 5 s capture that reduced in seconds with `--no-inline`.

Approach:

1. **Preflight probe for `instructions` mode (`bench/profile.py`, `bench/instructions.py`)**:
   - Replace the rigid `paranoid != -1` refusal for `instructions` mode with a lightweight preflight probe before building that tests the requested `perf` events and ring-buffer allocation (`-m`, sized to fit the host's `mlock` / `RLIMIT_MEMLOCK` budget across threads).
   - Keep `lock` and `cpu` modes' stricter `paranoid` / buffer / unwinding requirements intact.
   - Fail loud with an actionable error when the host genuinely cannot capture the requested events or buffers.
2. **Fast default reduction with opt-in inline attribution (`bench/profile.py`, `bench/instructions.py`)**:
   - Parameterize `--inline` in shared `bench/profile.py:perf_script` so `lock` and `cpu` modes keep `--inline` unchanged while `instructions` mode defaults to `--no-inline` so worker sweeps summarize in seconds.
   - Retain the raw `perf.data` recording and support an opt-in `--inline` flag when full inline stack attribution is needed.
   - Verify sample counts, folded-stack totals, and `RESOLVED` frame attribution between `--no-inline` and `--inline` on the same `perf.data`, and retain all existing lost-event (`PERF_RECORD_LOST`), throttling, multiplexing, and symbol-resolution checks.
3. **Verify**: add/update unit tests covering preflight probing, buffer sizing, `--no-inline` vs `--inline` reduction equivalence, and integrity rejections, and run `just bench-profile instructions` on a `perf_event_paranoid=1` Linux host.

Public API: none. Wire: none.

## Hosts

- linux - uses Linux `perf` and `/proc/sys/kernel/perf_event_paranoid`

## Closes

- [#12043](https://github.com/moq-dev/moq/issues/12043)
