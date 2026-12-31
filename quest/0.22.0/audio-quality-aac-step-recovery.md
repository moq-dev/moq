# [S] Repair chromium-aac-44100-step recovery regression

## Goal

Diagnose why `chromium-aac-44100-step` regressed from `0 ms` to `3.2-4.5 s` `recover_ms_max` after 2026-12-27 and repair the in-tree playback or mux defect with deterministic regression coverage (or file a `## Scheduled` 7-run Weekly ARM re-measure follow-up only if diagnosis proves intentional behavior) so `just test audio-quality --runtimes chromium --profiles step --codecs aac --enforce` and Weekly `Audio quality` pass cleanly.

Non-goals: raising `test/audio-quality/budgets.json:68-83` ceilings from local x86_64 captures without root-cause diagnosis or seven scheduled Weekly `ubuntu-24.04-arm` runs; duplicating [`audio-quality-congestion-budgets.md`](/quest/0.22.0/audio-quality-congestion-budgets.md) or [`audio-quality-artifact-budgets.md`](/quest/0.23.x/audio-quality-artifact-budgets.md); waiting on [`rattle-playout-spike.md`](/quest/0.23.x/rattle-playout-spike.md).

## Plan

Context from `#15080`: Weekly `Audio quality` run `52919732488` (job `163836724907`, `56ece31d6113`, 2026-12-31, `.github/workflows/suite-weekly.yml:396-483`) failed the enforced Chromium gate (`test/audio-quality/clients/js/grade.ts:48-67`) on `chromium-aac-44100-step`, whose `recover_ms_max` ceiling is `1100 ms` (`test/audio-quality/budgets.json:68-83`, vs `3000 ms` on `chromium-opus-48000-step` at `164-179`, `3000 ms` on `native-aac-44100-step` at `292-307`, and `3300 ms` on `native-opus-48000-step` at `388-403`). The `step` profile (`rs/moq-shaper/profiles/step.toml:1-24`, `test/audio-quality/README.md:37-54,76-78`) steps one-way delay from `5 ms` to `60 ms` at `30 s`, and `recovery()` measures the longest excursion outside one codec frame of rest or half a stretch hop (`test/audio-quality/clients/js/src/analyze.ts:87-133,264-270`). Local runs reproduced `recover_ms_max` of `3.2-4.5 s`.

1. Download the `audio-quality-run` artifact from Weekly run `52919732488` (job `163836724907`, `56ece31d6113`, 2026-12-31), confirm whether only `chromium-aac-44100-step` failed on ARM or another row also regressed, and compare `chromium-aac-44100-step` (`summary.json`, `.ndjson`, `.arrivals.ndjson`, shaper counters, player logs) against the last passing Weekly baselines `50650828222` (`b0e333cfd6`, 2026-12-20: `recover_ms_max = 0`, `av_lag_ms_p95 = 10.4`) and `52146400616` (`26768e166e`, 2026-12-27: `recover_ms_max = 0`, `av_lag_ms_p95 = 8.9`). Check specifically whether `publish_flush` / MPEG-TS PES cadence (`#14686`, `7efe1351aa`) or `Sync` anchor/easing (`js/watch/src/sync.ts:77-80,445-472,873-879`; `#14802` `4978a2435c`, `#14891` `cd2325af57`, `#14779` `759575b6b5`, `#14814` `cb7eb9f902`, `#14852` `e6e3d0f49f`) shifted.
2. Reproduce locally with `HARNESS_KEEP=1 just test audio-quality --runtimes chromium --codecs aac --profiles step --enforce --capture` and bisect between `26768e166e` and `origin/main` if attribution is not immediately clear from the trace.
3. Replay the captured arrivals deterministically (`test/audio-quality/README.md:182-212` "Diagnosing live rows" and `test/audio-quality/clients/js/replay.ts`) and reproduce the failure in fast unit or replay tests (`js/watch/src/sync.test.ts`, `test/audio-quality/`, or `rs/moq-mux`).
4. Fix the root cause with a deterministic regression test (plus negative control) running in fast merge-queue CI. If diagnosis reveals a `Sync` or playout invariant gap, add the failing trace or property to `doc/concept/audio-jitter/` so it guards both JS and future Rattle playout.
5. Budget policy: do not modify `test/audio-quality/budgets.json` from local x86_64 captures. If diagnosis proves intentional behavior legitimately requiring a higher ceiling, leave `test/audio-quality/budgets.json` unchanged in this PR and file a `## Scheduled` follow-up quest to collect the seven scheduled Weekly `ubuntu-24.04-arm` runs required by `test/audio-quality/budgets.json:2`.
6. Verify with `just check`, `just test audio-quality --runtimes chromium --codecs aac --profiles step --enforce`, `just test audio-quality --replays --enforce`, and `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - live Chromium audio-quality runs target Linux (`ubuntu-24.04-arm` in `.github/workflows/suite-weekly.yml:398`)
- x86_64
- aarch64

## Closes

- [#15080](https://github.com/moq-dev/moq/issues/15080)

## Related

- [Repair audio-quality congestion budget regressions](/quest/0.22.0/audio-quality-congestion-budgets.md) - sibling `0.22.0` audio-quality regression quest on congestion rows
- [Budget clicks, buzz, and clipping on live browser audio-quality rows](/quest/0.23.x/audio-quality-artifact-budgets.md) - separate artifact budget work scheduled for 2027-02-08
- [Spike: unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - future Rattle playout core that shares `doc/concept/audio-jitter/` invariants
