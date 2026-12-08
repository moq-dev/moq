# [S] Fix host-load video-content flake in test ts --revision

## Goal

`just test ts --revision` passes reliably under CPU contention without false `video-content` failures from transient wall-clock publisher stalls, while keeping `test/ts/decode.py`'s lossless-suffix check intact and preserving real exporter deadline-miss detection.

## Plan

Auto-planned 2026-12-07 from [moq-dev/moq#11094](https://github.com/moq-dev/moq/issues/11094) under the [questline](/quest/README.md) test-flake policy. Placed in [test-flakes-6](/quest/0.22.x-later/test-flakes-6/README.md) because it was observed in local runs on a loaded host (3 of 9 runs while testing [moq-dev/moq#10979](https://github.com/moq-dev/moq/pull/10979), confirmed on `main` too; escalate to `0-urgent` if a Nightly or release check hits it).

Verified state on `main`:
- `test/ts/run.sh:846` paces input in real time via `tsp -I file "$1" -P regulate --pcr-synchronous --wait-min 5 | moq ... import ts`, and `test/ts/run.sh:1088-1097` runs `test/ts/decode.py`.
- `rs/moq-mux/src/container/ts/export.rs:988-995` drops frames when `jitter.push(...) == Push::Late` (`"frame missed its deadline; dropped"`), and `test/ts/decode.py:206-208` fails with `Failure("video-content", "decoded pictures are not an intact suffix of the source")` on any mid-stream dropped picture.
- Not fixed by [moq-dev/moq#10012](https://github.com/moq-dev/moq/pull/10012), which intentionally keeps dropping late frames during a draining stall (`a_stall_drops_late_frames_and_recovers`).

Steps:
- Follow [test-flakes-6](/quest/0.22.x-later/test-flakes-6/README.md) rules: reproduce by pinning the publisher/exporter process to one core with `taskset` or injecting a controlled stall (never load the shared host CPU).
- Identify why the real-time `tsp` regulate pipe + `moq import ts` / `export ts` misses its exporter deadline under scheduling jitter (for example insufficient default export headroom in the test invocation, unbuffered/blocking pipe stall, or exporter scheduling bug) and fix the root cause without weakening `decode.py`'s suffix check or blindly adding retries.

Public API: none. Wire: none.

## Closes

- [#11094](https://github.com/moq-dev/moq/issues/11094)
