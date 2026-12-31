# [S] Diagnose Chromium AAC step recovery budget regression

## Goal

Restore the Chromium AAC 44.1 kHz step row to the enforced audio-quality budget, or document a justified re-measurement after diagnosing the recovery regression. This is separate from the congestion rows closed by #15058.

## Plan

- Inspect the arm Weekly `audio-quality` result for the commit containing #14852 and #14866, including the kept `chromium-aac-44100-step` capture.
- Compare its arrivals, replay trace, shaper counters, and player logs with the last passing baseline to determine whether the `recover_ms_max` and `av_lag_ms_p95` breach is caused by playback, jitter buffering, or the test host.
- Repair the playback defect with regression coverage when the cause is in the repository. If the behavior is intentional, collect the seven Weekly measurements required by `test/audio-quality/budgets.json` before changing a ceiling.

The arm Weekly run dispatched for the congestion-budgets branch is run 52919732488. The local captures from the congestion-budgets work show the step row over budget twice, while all congestion rows pass. The first kept capture is `.tmp/harness/audio-quality-sAHMS32D` with `av_lag_ms_p95 39.9 > 37` and `recover_ms_max 4503.1 > 1100`. The post-fix capture is `.tmp/harness/audio-quality-WSnWkcHJ` with `recover_ms_max 3252.9 > 1100`.

## Scheduled

- 2027-01-04 - review the arm Weekly run dispatched for the congestion-budgets branch and begin the seven-run measurement window if the breach reproduces.

## Related

- [#15058](https://github.com/moq-dev/moq/issues/15058) - the congestion budget issue whose native skip accounting is fixed by the preceding work.
