# [M] Add weekly report-only Firefox audio-quality lane

## Goal

Run `test/audio-quality` on headless Firefox in a weekly report-only CI lane (reusing the shared Playwright Firefox launcher in `test/interop/clients/js/harness.ts`) so Firefox audio playout regressions are measured continuously and seven scheduled weekly runs can calibrate `budgets.json` ceilings before enforcing.

Non-goals: enforcing Firefox budgets before seven weekly runs calibrate them (matching `test/audio-quality/budgets.json`'s 7-run rule); adding a Playwright WebKit lane (`js/net/src/connection/browser.ts:10-14` refuses WebTransport on AppleWebKit and Playwright WebKit is not Safari); fixing Firefox's track-change silence bug (tracked separately in [`/quest/0/firefox-audio-track-change-silence.md`](/quest/0/firefox-audio-track-change-silence.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14140](https://github.com/moq-dev/moq/issues/14140)): ✅ add a **weekly** report-only Firefox audio-quality lane matching the 7-run calibration rule, and drop the WebKit lane because `isWebTransportUserAgentSupported` in `js/net/src/connection/browser.ts:10-14` refuses WebTransport on AppleWebKit and Playwright WebKit is not Safari (rejected: adding a WebKit lane; enforcing uncalibrated Firefox budgets immediately).

### 1. Extend audio-quality schema, matrix, and runner for Firefox

- Add `"firefox"` to `Runtime` and `parseRow` in `test/audio-quality/clients/js/src/schema.ts:328, 349`.
- Add `"firefox"` to `RUNTIMES` in `test/audio-quality/clients/js/src/matrix.ts:18` (keeping `replay` rows tied to `"chromium"` so `--runtimes firefox` runs only live Firefox rows, and keeping default `just test audio-quality` behavior intentional and documented).
- Update `test/audio-quality/run.sh:197` so `firefox-*` rows build the page and invoke `driver.ts` with `--engine firefox` (or derived from runtime).

### 2. Wire Firefox into `driver.ts` via shared `harness.ts` launcher

- Update `test/audio-quality/clients/js/driver.ts` to accept an engine/runtime option and pass `"firefox"` to `launch(args, engine)` in `test/interop/clients/js/harness.ts:116-148`, reusing its Nix `LD_LIBRARY_PATH` handling and `firefoxUserPrefs` (`javascript.options.asyncstack: false`, autoplay prefs) instead of duplicating launcher logic.
- Ensure Chromium-only probes (such as `AudioContext.renderCapacity` / `render_load`) degrade cleanly to `null` (unmeasured) on Firefox without voiding rows, while preserving the WebTransport, shaper, and render-clock drift void checks.

### 3. Add weekly report-only job step and docs

- Add a report-only `just test audio-quality --runtimes firefox --capture` step (without `--enforce`, with `HARNESS_KEEP: 1`) to the `audio-quality` job in `.github/workflows/suite-weekly.yml:290-375` (or split into a parallel job if total runtime approaches the 90-minute timeout) so 45-day `audio-quality-run` artifacts accumulate seven weekly calibration samples.
- Update `test/audio-quality/README.md` to document the `firefox` runtime and its report-only calibration status.

### 4. Verification

- Run `just test audio-quality --runtimes firefox --profiles mild --codecs opus --duration 20` locally to confirm WebTransport transport, clean sample collection, and zero spurious voids.
- Update and run `test/audio-quality` unit tests (`matrix.test.ts`, `analyze.test.ts`, `run.test.ts`) and `just check`.

Public API: none. Wire: none.

## Related

- [#14140](https://github.com/moq-dev/moq/issues/14140) - cross-browser audio-quality coverage item
- [Eliminate Firefox audio silence gaps during audio track changes](/quest/0/firefox-audio-track-change-silence.md) - existing Firefox audio track-change silence investigation
- [Investigate baseline audio-quality artifacts and enforce clipping budgets](/quest/0.22.0/audio-quality-artifact-budgets.md) - sibling split from `#14140` for artifact budgets
