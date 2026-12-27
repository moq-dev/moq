# [S] Isolate focused bench-browser scenario runs from microbenchmarks

## Goal

Focused `--scenarios` runs of `just bench-browser` (such as `--scenarios media`) run only the requested scenarios without failing on unrelated microbenchmarks or harness tests, while full and `--smoke` runs preserve all microbenchmarks, `frames.ts` batching-ratio coverage, and harness test checks, and the arm64 `ietf` 1000 B `maxBatchedRatio` failure is investigated separately with repeated samples.

Boundaries and non-goals: do not blindly raise `maxBatchedRatio` (`0.8`) in `js/net/bench/frames.ts:27`, do not remove `frames.ts` or any microbenchmark from full/weekly runs, and keep `sh/gh/test-inventory.py` passing without adding allowlist exemptions.

## Plan

Decided 2026-12-27 (afk, /quest-afk): ✅ add a `micro` scenario token parsed in `bench/browser/run.sh` before building `moq-relay` or launching microbenchmarks, run `bun test` harness tests only on full (no `--scenarios`) runs, record selected scenarios and microbenchmark status in `report.json`, and investigate the arm64 `ietf` 1000 B `maxBatchedRatio` failure separately with repeated samples (rejected: adding a separate `--skip-micro` flag, running `bun test` on every focused scenario run, or raising `maxBatchedRatio` without root-cause evidence).

### 1. Parse and route `--scenarios` in `bench/browser/run.sh`

- Today `bench/browser/run.sh:38-45` forwards `--scenarios <csv>` verbatim to `driver.ts` and `bench/browser/run.sh:109-113` unconditionally runs all 7 `bench/browser/micro.ts` fixtures and `bun test ./fixture.test.ts ./summary.test.ts ./consoles.browser.ts` before `driver.ts` starts.
- Parse `--scenarios` in `bench/browser/run.sh` before building `moq-relay` or running `micro.ts`:
  - Valid tokens: `micro`, `transport`, `cmaf`, `media`, `racing`, `stats`. Fail fast with exit code 2 on empty or unknown tokens.
  - When `--scenarios` is omitted (including `just bench-browser` and weekly CI's `just bench-browser --smoke` in `.github/workflows/suite-weekly.yml:140`), run the full suite: all 7 microbenchmarks (`micro.ts`), `bun test ./fixture.test.ts ./summary.test.ts ./consoles.browser.ts`, and all 5 driver scenarios.
  - When `--scenarios` is explicitly passed:
    - Run the 7 `micro.ts` benchmarks only if `micro` is selected.
    - Skip `bun test ./fixture.test.ts ./summary.test.ts ./consoles.browser.ts` on focused runs so `--scenarios media` or `--scenarios micro` stays isolated from unrelated browser/unit tests (keep the literal `./fixture.test.ts ./summary.test.ts ./consoles.browser.ts` command in `run.sh` so `sh/gh/test-inventory.py` still discovers them).
    - Filter `micro` out of the CSV forwarded to `driver.ts` (`bench/browser/driver.ts:34, 60-63` stays scoped to `transport,cmaf,media,racing,stats`).
    - If no driver scenarios remain (e.g. `--scenarios micro`), skip building `moq-relay`, bundling `driver.ts` variants (`bun build.ts`), spawning the relay, and running `driver.ts`.
- Update `bench/browser/run.sh` header usage and `bench/browser/README.md` to document `micro` and focused `--scenarios` behavior.

### 2. Record scenario and microbenchmark provenance in `report.json`

- `bench/browser/driver.ts:210-245` already records `revisions`, `browser`, and `host`, but does not record which scenarios were selected or whether microbenchmarks ran.
- Include the selected `scenarios` list and microbenchmark execution status (passed from `run.sh` via environment or flag, e.g. whether `micro` ran and its benchmark list) in `report.json` so a focused `--scenarios media` report can never be mistaken for a passing full-suite run that checked `frames.ts`.

### 3. Investigate the arm64 `ietf` 1000 B `maxBatchedRatio` failure separately

- In [#14440](https://github.com/moq-dev/moq/issues/14440), `ietf: 1000 byte frames at 12.5 per chunk cost 8189 ns/frame, over 0.8x the 10217 ns of one per chunk` failed in `js/net/bench/frames.ts:203-209` on shared Linux arm64.
- Run repeated samples of `bun bench/browser/micro.ts --bench frames` on arm64 (isolated vs. shared load) to separate host noise / JIT warmup variance from a real per-frame cost in `js/net/src/ietf/` (e.g. `handleGroup`, `Reader`, or timeline scan).
- Fix an actual bottleneck if measurements prove one; otherwise keep `maxBatchedRatio = 0.8` unchanged and document the repeated-sample measurements in the PR.

### 4. Verification

- Add CLI tests for `bench/browser/run.sh` (registered with `sh/gh/tooling-tests.py` / `sh/gh/test-inventory.py`) covering:
  - `--scenarios media` (skips `micro.ts` and `bun test`, forwards `--scenarios media` to `driver.ts`, records `scenarios` in report metadata);
  - `--scenarios micro` (runs `micro.ts`, skips `moq-relay` and `driver.ts`, and fails if `frames` fails);
  - default / all scenarios (runs `micro.ts`, `bun test`, and `driver.ts`, and fails if a `frames` control fails);
  - invalid scenario token (fails fast with exit 2).
- Run `just bench-browser --smoke --scenarios media`, `just bench-browser --smoke --scenarios micro`, `just bench-browser --smoke`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14440](https://github.com/moq-dev/moq/issues/14440)
