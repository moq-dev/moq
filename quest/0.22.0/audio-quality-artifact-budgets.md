# [S] Budget clicks, buzz, and clipping on live browser audio-quality rows

## Goal

`just test audio-quality --runtimes chromium --enforce`, which Weekly runs, fails when a live Chromium row clicks, buzzes, or clips. Every replay row in `test/audio-quality/budgets.json` already budgets all four artifact metrics.

Non-goals: duplicating `moq-dev/bench`'s packet-loss concealment or DNSMOS perceptual scoring scenarios inside `test/audio-quality`; adding cross-browser lanes (tracked in [`audio-quality-firefox.md`](/quest/0.22.x/audio-quality-firefox.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14140](https://github.com/moq-dev/moq/issues/14140)): ✅ budget the live rows only once their baselines are clean across Weekly calibration runs (rejected: an immediate blanket zero gate that breaks CI on known baseline issues).

- Read `clicks_total`, `buzz_ms_total`, `clipped_samples_total`, and `true_peak_dbtp_max` for each Chromium row from the `audio-quality-run` artifacts of the seven scheduled Weekly runs from 2026-12-27 to 2027-02-07, the count and rule every other browser ceiling uses (the `note` in `budgets.json`). They are the first with the render worklet's underrun fade fixed, which made the one click seen before them.
- Explain and fix any click, buzz, or clipped sample they show, replaying the row's captured arrivals as the README's "Diagnosing live rows" describes. Then add the four keys to every Chromium row, with zero for the counts and a true-peak ceiling from the measurement.
- Update the `clicks` and `buzz_ms` descriptions in `test/audio-quality/clients/js/src/schema.ts`, the README's "Clicks and clipping", and the `note` to say the browser rows are budgeted.

Verify with `just test audio-quality --runtimes chromium --enforce` and `just check`.

Public API: none. Wire: none.

## Scheduled

- 2027-02-08 - the seventh scheduled Weekly run with the fade fixed is 2027-02-07

## Closes

- [#14140](https://github.com/moq-dev/moq/issues/14140)

## Related

- [Add weekly report-only Firefox audio-quality lane](/quest/0.22.x/audio-quality-firefox.md) - sibling split from `#14140` for weekly Firefox coverage
