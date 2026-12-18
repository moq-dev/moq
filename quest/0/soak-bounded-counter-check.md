# [S] Fix bounded counter leak detection in test soak

## Goal

`Tests (test soak)` reliably detects real task and memory leaks without false positives from bounded per-session `worker_tasks` churn.

Non-goals: raising `--max worker_tasks` to a small nonzero slope that would mask slow unbounded leaks, disabling `worker_tasks` checking, or removing `test soak` from Nightly.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12368](https://github.com/moq-dev/moq/issues/12368)): ✅ fix discrete bounded counter leak detection (`worker_tasks`, `tasks`, `fds`) in `test/lib/growth.py` and `test/soak/run.sh` (using a ceiling/band or longer post-warmup window rather than strict `slope <= 0` over ~82 s) and check whether the one-off `uring allocated` +65.1 KiB/s spike reproduces (rejected: raising `--max worker_tasks` to a small nonzero slope, Close).

Placed in `0` because `Tests (test soak)` is a Nightly release-check member (added in [moq-dev/moq#11802](https://github.com/moq-dev/moq/pull/11802)) and has failed both runs so far:
- Run [49861876376](https://github.com/moq-dev/moq/actions/runs/49861876376/job/153648597787): `uring worker_tasks: +0.0247/s (limit +0.0000/s), 34 -> 34 GROWING`. In `samples.jsonl`, `worker_tasks` stayed strictly bounded in `[30, 34]` after the 180 s warmup, already hitting 34 at t=36 s, yet Theil-Sen median slope over ~50 samples (~82 s) came out positive because discrete integer churn sampled 0.5 s after stalled-viewer exits clustered near the upper bound of the band.
- Run [49703796608](https://github.com/moq-dev/moq/actions/runs/49703796608/job/153107326955): one-off `uring allocated: +65.1 KiB/s (limit +12.0 KiB/s), 15.9 -> 20.5 MiB GROWING`, which dropped back to `+4.6 KiB/s` in the next run.

Approach:
- Update `test/lib/growth.py` (and `test/soak/run.sh`) so discrete bounded resource counters (`worker_tasks`, `tasks`, `fds`) are judged by a method tolerant of bounded integer oscillation (such as requiring the counter to exceed a warmup ceiling/band or checking net growth over a longer post-warmup window rather than strict Theil-Sen `slope <= 0` over ~82 s), while verifying every leak mutation under `test/soak/mutations/*.patch` is still caught cleanly.
- Add unit tests in `test/lib/` pinning both: (a) a bounded oscillating integer series (`[30..34]` starting and ending at 34) passes, and (b) a genuinely leaking counter (even +1 every few cycles) fails loudly.
- Run `just test soak` on Linux (including the `uring` lane) to check whether the `uring allocated` +65.1 KiB/s spike reproduces; if it does, diagnose and fix or file a dedicated issue with heap-profile evidence (`relay.*.heap`).

Public API: none. Wire: none.

## Hosts

- linux - `test/lib/growth.py` reads `/proc/<pid>` and `test/soak/run.sh` runs `moq-relay` with `--runtime-io-uring` and `jemalloc`

## Closes

- [#12368](https://github.com/moq-dev/moq/issues/12368)

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - includes `Tests (test soak)` as a release-gating member
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - Nightly triage that reported this failure
