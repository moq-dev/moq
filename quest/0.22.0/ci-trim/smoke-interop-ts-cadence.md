# [M] Deduplicate Smoke, trim daily IETF Interop, and scope TS validation to weekly + TS diffs

## Goal

Eliminate 4x duplicated cross-language client matrices in `.github/workflows/smoke.yml` (moving Smoke to weekly + post-release dispatch), reduce daily `interop.yml` IETF checks to one pair on the latest draft (full 3-draft matrix weekly), and run `.github/workflows/ts.yml` weekly plus on TS/SRT diffs while dropping real-time duplicates of `--sim` arms.

Non-goals: dropping any published channel from release verification, weakening `moq-lite` cross-language interop, changing `ietf-conformance.yml`, or moving `ts.yml` runners (handled by [ci-public-async-runners](/quest/0.22.0/ci-public-async-runners.md)).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ deduplicate Smoke + move published/upstream Smoke to weekly + post-release trigger, narrow daily `interop-ietf` to 1 pair on latest draft (3-draft full matrix weekly), and move `ts.yml` to weekly + path-triggered on `rs/moq-{mux,srt}/**` & `test/ts/**` (~1,085 job-min/wk cut; rejected: keeping daily unconditional runs).

Changes:

1. **`.github/workflows/smoke.yml`** (-590 m/wk from 99.7 m/day = 698 m/wk):
   - Change the cron schedule from daily (`0 8 * * *`) to weekly (e.g., Sunday `0 8 * * 0`), keeping `workflow_dispatch` and `push` on `test/smoke/**`.
   - Trigger post-release Smoke **after** publication actually finishes (e.g. from the final step of `apt-repo.yml` after `just infra apt publish` completes, and/or on `release-rs.yml`/`release-js.yml` completion) rather than from async `sh/gh/trigger-repo-publish.sh`, and pass an expected `tag`/version input into `smoke.yml` so installing an older cached package fails instead of reporting a false green.
   - Stop running the full 6x12 cross-language + Playwright + token matrix 4x: run the full cross-language matrix on **one** channel (`apt`, or `nix` for `main`), and run a fast 1-pair `rust -> rust` + `moq auth` + negative-control binary health check on the other 3 channels (`cargo`, `docker`, and `nix`/`apt`), since every non-Rust client installs identically from its registry across all 4 jobs.
   - Keep the `moxygen` job (`smoke.yml:493-534`) and `test/smoke/moxygen.sh` running on the weekly `smoke.yml` schedule (cutting it from 7x/wk to 1x/wk, saving ~42 m/wk) instead of deleting it, so `test/smoke/freshness.sh:126-138` stays green and latest-image Moxygen WebTransport + namespace error coverage is preserved.
2. **`.github/workflows/interop.yml` & `test/interop/interop.sh`** (-105 m/wk from 17.2 m/day):
   - In daily scheduled runs, change `Interop (moq-transport)` (`interop.yml:115-122`) from `--all --versions ietf` (all 7x11 clients x 3 drafts `18, 20, 22`) to a single `rust,js` pair on the latest draft (`--publishers rust,js --subscribers rust,js --versions moq-transport-22`), matching `AGENTS.md`'s rule that IETF is a low-effort compatibility layer.
   - Run the full `--all --versions ietf` matrix weekly (via an input or Sunday check in `interop.yml` / `weekly.yml`).
3. **`.github/workflows/ts.yml`** (-380 m/wk from 65.8 m/day = 461 m/wk):
   - Change the cron schedule from daily to weekly (`0 8 * * 0`), plus a `push` trigger on `main` path-filtered to `rs/moq-mux/**`, `rs/moq-srt/**`, `rs/moq-cli/**`, `test/ts/**`, and `.github/workflows/ts.yml` with `concurrency: cancel-in-progress: false` (so a second landing never cancels an in-flight ~50-minute TS run on `main`).
   - Remove real-time steps that strictly duplicate a `--sim` step already in `ts.yml` (e.g., `TS late join to one program of an MPTS` at lines 148-155, directly duplicated by `TS late join latency` `--sim` at lines 156-163).
4. **Alert coverage (`.github/workflows/alert.yml` & `sh/gh/alert.test.ts`)**:
   - Update `.github/workflows/alert.yml:85-86` and `sh/gh/alert.test.ts` so `TS` alerts on `push` (to `main`) as well as `schedule`, and `Smoke` alerts on post-release `workflow_dispatch` (or `workflow_run`) as well as `schedule`, ensuring failures on the new triggers never go silent.
5. **Validation**: run `just ci` (`actionlint`, `zizmor`, `just gh check`, `just gh test`).

Public API: none. Wire: none.

## Related

- [Verify the first public-async runs of the moved x86 Linux CI jobs](/quest/0.22.0/ci-public-async-runners.md) - routes `ts.yml` onto `public-async`
- [Isolate wire-compat in its own Interop job](/quest/0.22.0/ci-isolate-wire-compat.md) - also edits `interop.yml`
- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - updated cadence for Smoke, Interop, and TS
