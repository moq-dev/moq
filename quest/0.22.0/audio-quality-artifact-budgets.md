# [S] Investigate baseline audio-quality artifacts and enforce clipping budgets

## Goal

Explain and fix the known baseline audio-quality artifacts in `test/audio-quality`, add true-peak and clipped-sample metrics to the schema and reports, enforce artifact budgets on replay and live browser rows once their baselines are clean, and remove stale `test.failing` wording from `test/audio-quality/README.md`.

Non-goals: adding a blanket zero gate before fixing existing baseline failures; duplicating `moq-dev/bench`'s packet-loss concealment or DNSMOS perceptual scoring scenarios inside `test/audio-quality`; adding cross-browser lanes (tracked in [`audio-quality-firefox.md`](/quest/0.22.x/audio-quality-firefox.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14140](https://github.com/moq-dev/moq/issues/14140)): ✅ narrow scope to fixing the known baseline artifacts before gating and adding true-peak/clipped-sample budgets in `test/audio-quality`, leaving loss and DNSMOS perceptual scenarios to `moq-dev/bench` (rejected: adding an immediate blanket zero gate that breaks CI on known baseline issues; porting DNSMOS into `test/audio-quality`).

### 1. Fix replay `relay-mic-rtt40` buzz and budget replay clicks/buzz at 0

- Investigate and explain/fix the existing `170.7 ms` `buzz_ms` reported on replay `relay-mic-rtt40` (`test/audio-quality/budgets.json:520`, detected by `test/audio-quality/clients/js/src/clicks.ts`).
- Once every replay row measures `0` clicks and `0` `buzz_ms`, add `clicks_total: 0` and `buzz_ms_total: 0` ceilings to all replay rows in `test/audio-quality/budgets.json` (which already gate PRs via `sh/dispatch.sh:251, 625`).

### 2. Add true-peak and clipped-sample metrics and budgets

- Add 4x-oversampled true-peak (`dBTP`) and clipped-sample count metrics to `METRICS` / `Sample` in `test/audio-quality/clients/js/src/schema.ts`, compute them in the audio-quality tap/replay/analyzer (`test/audio-quality/clients/js/src/tap.ts`, `tap-worklet.ts`, `analyze.ts`, `replay.ts`), and add unit tests covering clean signals vs. clipped/inter-sample-peak fixtures.
- Budget true-peak and clipped-sample ceilings in `test/audio-quality/budgets.json` for replay rows immediately and for live browser rows once measured.

### 3. Investigate weekly Chromium `aac bursty` click and budget live browser rows

- Investigate the 1 click observed on weekly Chromium `aac bursty` (`.github/workflows/suite-weekly.yml:321-330`) using the saved `audio-quality-run` capture artifacts and fix or explain its root cause.
- Once clean across weekly calibration runs, add `clicks` and `buzz_ms` budgets to live Chromium browser rows in `test/audio-quality/budgets.json` and update the `METRICS` descriptions in `test/audio-quality/clients/js/src/schema.ts:116-128`.

### 4. Clean up stale `test.failing` documentation

- Update `test/audio-quality/README.md:281-285` to remove the stale claim that `playout.test.ts` and `emitter.test.ts` hold `test.failing` assertions (none remain in either file) and document the new true-peak / clipped-sample metrics and enforced artifact budgets.

### 5. Verification

- Run `just test audio-quality --replays --enforce`, unit tests under `test/audio-quality/clients/js/`, and `just check`.

Public API: none. Wire: none.

## Closes

- [#14140](https://github.com/moq-dev/moq/issues/14140)

## Related

- [Add weekly report-only Firefox audio-quality lane](/quest/0.22.x/audio-quality-firefox.md) - sibling split from `#14140` for weekly Firefox coverage
