# [S] Investigate and bound audio clock recovery on congestion and native step

## Goal

Audio `congestion` rows return to the shared clock within the playout rule's bound (or document the physical outage-plus-drain floor if 2 s cannot be met without pitch/trim regressions), and native Opus `step` no longer takes > 2 s to converge, unblocking enforcement of native `audio-quality` rows.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10975](https://github.com/moq-dev/moq/issues/10975)):
- ✅ Plan in `0.22.x-later`, re-checking the 12 s native Opus `step` outlier after the native stretch drift fix lands (rejected: closing as duplicate/outage floor without verifying traces).

Implementation guidance:
- **Native Opus `step` outlier** (2026-12-05 run `47539293240`: `recover_ms = 11999.7 ms` with 0 stalls/underruns/trims, vs 500-1750 ms on other nights): now that [moq-dev/moq#11446](https://github.com/moq-dev/moq/pull/11446) fixed steady-state stretch drift and WSOLA phase alignment, re-measure native `step` across repeated runs; if any > 2 s convergence remains, diagnose and fix the remaining cause.
- **Congestion rows** (`test/audio-quality/README.md`: 1 Mbit/s -> 16 kbit/s for 1.5 s behind a 1 s queue; peaks 4.25-4.75 s Chromium, 2.75-3.0 s native): inspect traces to separate the unavoidable 1.5 s blackout + queue drain from post-drain WSOLA convergence (`CAP = 10%`, `GAIN = 500 ms`, and since [moq-dev/moq#11446](https://github.com/moq-dev/moq/pull/11446) a speed-up that waits for a stall's depth trough to leave its 500 ms `TROUGH` window, in `rs/moq-audio/src/stretch.rs`). Fix unnecessary convergence lag if possible without increasing audible pitch distortion or trims; if the physical blackout + drain floor genuinely exceeds 2 s, surface a PR decision on measuring `recover_ms` from outage end or documenting the post-outage bound in `doc/concept/audio-jitter.md` and `test/audio-quality/budgets.json`.

Public API: none. Wire: none.

## Closes

- [#10975](https://github.com/moq-dev/moq/issues/10975)

## Related

- [Audio bufferbloat A/V](/quest/0.22.0/audio-bufferbloat-av.md) - tracks enforcing native `audio-quality` rows
