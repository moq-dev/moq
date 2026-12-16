# [S] Shorten the JS check's build-then-report critical path

## Goal

Cut a warm `@moq/net` edit's `just js check-changed` from about 10 s to 3 to 5 s, measured with `bench/js-loop.py`, by overlapping each package's API report with the builds still running and trimming the per-package packaging cost, without changing what the check verifies.

## Plan

[moq-dev/moq#11645](https://github.com/moq-dev/moq/pull/11645) streams completed builds to a single reporter, shares parsed dependency sources, skips packaging checks on unchanged output, and uses Bun for the declaration consumer checks.

Incremental builds and native emit, carried from the original quest, decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU): ✅ keep native `bun check --no-script` for typechecking, move `test-dts/tsconfig.json` checks from `tsc` to `bun check --no-script` where equivalent (verifying identical `.d.ts` strictness), and adopt `tsgo` for `.d.ts`/`.js` emit where `bun check` emits no declarations, with persistent `.tsbuildinfo` and no `rm -rf dist` (pruning only orphaned outputs; `just js clean` still wipes), eliminating typecheck passes `bun check` or `tsgo -b` already covers (rejected: keeping slow JS `tsc -b` for emit). Note from [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280): the workspace's `typescript` 7.0.2 already is the native compiler, and `@moq/net`'s `tsc -b` emitted from scratch in 0.30 s against 0.45 s incrementally, so measure what each part saves before keeping it.

Repeat builds to cover, from the deleted `js-check-task-dist-race` quest: [moq-dev/moq#11369](https://github.com/moq-dev/moq/pull/11369)'s checkout-wide `dist/` lock serializes concurrent `js-check` tasks, so a run selecting every JS package (a `flake.nix` edit) ran 47 `build` scripts for about 25 packages, such as `@moq/clock` ×9, `@moq/signals` ×7, `@moq/qmux` ×7, `@moq/net` ×6, and `@moq/json` ×4, one after another. Decided 2026-12-12 (maintainer, [moq-dev/moq#11510](https://github.com/moq-dev/moq/pull/11510#issuecomment-7668118319)): ✅ make those repeat builds nearly free through packaging reuse and incremental emit together, since each `build` also pays `package.ts` cost unless a no-op rebuild skips it (rejected: building each package once per run through batch mode, which #11369 declined because one failing package would uncache the whole batch). Re-measure that run's `build` count and wall time after incremental emit, for information; the Goal stays the warm `@moq/net` edit.

The incremental prototype is still an experiment. A staged incremental `@moq/net` emit measured 6.07 s median against 6.31 s clean in adjacent warm runs, inside the spread. Measure again with orphan pruning and version stamping before adopting it.

The warm target remains unverified. On shared Azure ARM, `bench/js-loop.py --actions check --scenarios internal` measured 9.89 s median before and 6.31 to 14.10 s after across runs, with median CPU down from 72.39 s to 63.71 s in one experimental run. Re-measure on the original 10-CPU macOS host. In a warm trace all builds and Node loads finished by 3.64 s but the reporter finished at 6.62 s. Profile the dependent renders next. Reuse must still account for workspace source changes that affect the rendered types, and the merge gate must always render afresh.

Not in scope, decided 2026-12-11 (maintainer, [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280#issuecomment-7609799525)): ✅ keep `uv run --no-project python sh/js/install.py frozen` (rejected: the original quest's Bun-native install check, measured at 0.06 to 0.26 s per call against a check of about 10 s, which would duplicate `sh/js/install.py`'s fingerprint).

Public API: none. Wire: none.
