# [S] Shorten the JS check's build-then-report critical path

## Goal

Cut a warm `@moq/net` edit's `just js check-changed` from about 10 s to 3 to 5 s, measured with `bench/js-loop.py`, by overlapping each package's API report with the builds still running and trimming the per-package packaging cost, without changing what the check verifies.

## Plan

Follows [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280), which left the check at about 10.5 s wall and 40 s CPU (from 46 s and 113 s), with this critical path on a 10-CPU macOS host:

- Package builds take about 6 to 7 s together, with `@moq/publish` and `@moq/watch` last. Each package's `bun ../common/package.ts` costs about 0.5 s wall and 2 s CPU alone (Babel-parsing every source and declaration for the constructor check, scanning every emitted file's imports, and publint), more than its `tsc` emit.
- `js/common/api.ts` then renders the reports of every selected published package in one process, about 3.5 s, since an edit to a workspace dependency's sources misses each dependent's cache entry.

Approach:

1. Run `api.ts` as one long-lived process for the check and hand it each package as soon as that package's build finishes, so reports render beside the remaining builds; keep one process so the parsed standard library stays shared.
2. Profile `package.ts` and cut its repeated work, such as parsing each file once for both the constructor and import checks, and run publint only where the manifest or file list changed.
3. Incremental builds and native emit, carried from the original quest, decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU): ✅ keep native `bun check --no-script` for typechecking, move `test-dts/tsconfig.json` checks from `tsc` to `bun check --no-script` where equivalent (verifying identical `.d.ts` strictness), and adopt `tsgo` for `.d.ts`/`.js` emit where `bun check` emits no declarations, with persistent `.tsbuildinfo` and no `rm -rf dist` (pruning only orphaned outputs; `just js clean` still wipes), eliminating typecheck passes `bun check` or `tsgo -b` already covers (rejected: keeping slow JS `tsc -b` for emit). Note from [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280): the workspace's `typescript` 7.0.2 already is the native compiler, and `@moq/net`'s `tsc -b` emitted from scratch in 0.30 s against 0.45 s incrementally, so measure what each part saves before keeping it.
4. Only if the maintainer picks it below: the original quest's Bun-native install check in place of `uv run --no-project python sh/js/install.py frozen`.

Public API: none. Wire: none.

## Waiting

- Maintainer: Drop the original quest's Bun-native install check, which [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280) measured at 0.06 to 0.26 s per `uv`-started call against a check of about 10 s?
  - Drop it (Recommended) - no measurable gain, and it would be a second implementation of `sh/js/install.py`'s fingerprint
  - Implement it in this quest - follows the original plan at that cost

## Related

- [Doc site rebuild on declaration edits](/quest/0.22.0/dev-loops/doc-site-incremental.md) - the other remaining cost, on declaration-changing edits
