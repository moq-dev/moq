# [S] Repair audio-quality congestion budget regressions

## Goal

Diagnose and repair the Chromium AAC/Opus and native Opus congestion audio-quality budget regressions (re-verifying on current `origin/main` after `#14852` and `#14866`, fixing any remaining playback defect, and filing a scheduled re-measure follow-up only if justified by `test/audio-quality/budgets.json`'s rule) so `just test audio-quality --runtimes chromium --enforce` and `just test audio-quality --runtimes native --codecs opus --profiles congestion --enforce` pass cleanly.

Non-goals: loosening `test/audio-quality/budgets.json` ceilings blindly without root-cause diagnosis; duplicating [`audio-quality-artifact-budgets.md`](/quest/0.23.x/audio-quality-artifact-budgets.md) (clicks/buzz/clipping scheduled `2027-02-08`) or [`audio-quality-firefox.md`](/quest/0.24/audio-quality-firefox.md); overriding `nixpkgs` locally in `flake.nix` for `GO-2026-7038`.

## Plan

Context from `#15058` (Weekly run `52146400616` on 2026-12-27, job `161246945041`, reproducing prior run `50650828222` on 2026-12-20): four of the five findings are already resolved or tracked elsewhere (JS coverage via `#14646` / `6e1426bebb0`, closing `#14643`; JS audit via `#14685` / `51d5d34b115`, closing `#14636`; Python audit via `#14685` / `51d5d34b115`; and Go audit `GO-2026-7038`, tracked in [`go-audit-toolchain-and-modzip.md`](/quest/parked/go-audit-toolchain-and-modzip.md)). Only the signal-only audio-quality congestion regressions remain open:

- `chromium-aac-44100-congestion` (`test/audio-quality/budgets.json:196-210`): exceeded `stalled_share` (`0.068 > 0.062`).
- `chromium-opus-48000-congestion` (`test/audio-quality/budgets.json:211-225`): exceeded `trimmed_ms_per_min` (`2314.2 > 2200`), `stalled_share` (`0.072 > 0.062`), `silence_share` (`0.075 > 0.067`), `av_lag_ms_p95` (`45.8 > 37`), and `target_ms_p95` (`522 > 450`).
- `native-opus-48000-congestion` (`test/audio-quality/budgets.json:436-450`, run without `--enforce` at `.github/workflows/suite-weekly.yml:461`): exceeded `player_skips_per_min` (`23.9 > 15`).

Two post-baseline audio fixes landed since those runs (`#14852` / `e6e3d0f49f8` in `js/hang` and `js/watch`; `#14866` / `770c0182054` in `rs/moq-audio` and `rs/moq-mux`).

1. Re-run `HARNESS_KEEP=1 just test audio-quality --runtimes chromium --enforce --capture` and `HARNESS_KEEP=1 just test audio-quality --runtimes native` (checking native report rows explicitly since `.github/workflows/suite-weekly.yml:461` omits `--enforce`) on current `origin/main` (post-`#14852`/`#14866`). Note the exact baseline failures and kept run artifacts.
2. For any row still failing, diagnose root cause using captured arrivals/replay traces for browser rows (`test/audio-quality/README.md`) and `moq play --metrics` samples, shaper counters, and player logs in the kept run directory for native rows. Repair the playback/jitter/buffer defect with regression tests (and negative controls). If a justified intentional change warrants re-measuring ceilings under `budgets.json`'s 7-run Weekly CI rule, file a `## Scheduled` follow-up quest (as [`audio-quality-artifact-budgets.md`](/quest/0.23.x/audio-quality-artifact-budgets.md) does) rather than committing local measurements. If `#14852`/`#14866` already fixed all three rows locally, confirm with a passing Weekly `audio-quality` run (scheduled or dispatched on `ubuntu-24.04-arm`) on a commit containing `#14852` and `#14866`, record the passing capture evidence, and verify whether any flaky margin or missing regression test remains before closing `#15058`.
3. Verify `just check`, `just test audio-quality --runtimes chromium --enforce`, `just test audio-quality --runtimes native --codecs opus --profiles congestion --enforce`, and `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - live browser and native audio-quality runs target Linux (`ubuntu-24.04-arm` in `.github/workflows/suite-weekly.yml:398`) and native rows require Linux ALSA/PulseAudio (`test/lib/pulse.py`)
- x86_64
- aarch64

## Closes

- [#15058](https://github.com/moq-dev/moq/issues/15058)

## Related

- [Bump Go toolchain past GO-2026-7038 and audit sh/go/modzip](/quest/parked/go-audit-toolchain-and-modzip.md) - owns the Go stdlib `GO-2026-7038` audit finding from `#15058`
- [Budget clicks, buzz, and clipping on live browser audio-quality rows](/quest/0.23.x/audio-quality-artifact-budgets.md) - separate artifact budget work scheduled for 2027-02-08
- [Add weekly report-only Firefox audio-quality lane](/quest/0.24/audio-quality-firefox.md) - separate cross-browser audio-quality lane
