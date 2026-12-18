# [S] Reuse successful JS package builds within a single local check dispatch

## Goal

Skip redundant dependency `build` scripts during all-package local JS checks (such as after a `flake.nix` edit) by reusing successful builds within a single `sh/dispatch.sh` dispatch without coupling per-package failure verdicts or affecting clean merge-gate builds, verified by before/after build count and wall time.

Non-goals: persistent incremental `tsgo` emit across dispatches (unless separately measured to help on top of this), or weakening clean merge-gate builds.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12227](https://github.com/moq-dev/moq/issues/12227)): ✅ implement per-dispatch package build reuse with isolated per-package verdicts, explicitly revisiting the 2026-12-12 decision in [moq-dev/moq#11510](https://github.com/moq-dev/moq/pull/11510#issuecomment-7668118319) (rejected: persistent incremental `tsgo` emit alone; closing).

Context from [#12227](https://github.com/moq-dev/moq/issues/12227):
- [moq-dev/moq#11369](https://github.com/moq-dev/moq/pull/11369)'s checkout-wide `.tmp/js-dist.lock` serializes concurrent `quest test` `js-check` units, and an all-package run executes ~47 `build` scripts for ~25 packages (e.g., `@moq/clock` ×9, `@moq/signals` ×7, `@moq/qmux` ×7, `@moq/net` ×6, `@moq/json` ×4).
- `sh/dispatch.sh` already creates a per-dispatch `TMPDIR` containing `moq-js-built` (`sh/dispatch.sh:549`), and `sh/js/workspace.py` already serializes `dist/` access under `.tmp/js-dist.lock` and reads/writes `moq-js-built` (`sh/js/workspace.py:434-441`).
- Note: [moq-dev/moq#12192](https://github.com/moq-dev/moq/pull/12192) meets the separate warm `@moq/net` critical-path goal (`js-check-critical-path.md`).

Guidance:

1. Under the existing `.tmp/js-dist.lock` in `sh/js/workspace.py`, record each package whose `build` script succeeded during the current local dispatch in a dedicated per-dispatch file under `TMPDIR` (separate from `moq-js-built` read by `js-doc`'s `site_key`, or deduped/filtered before `site_key` hashes it so unselected runtime dependencies do not churn the local site cache), and skip re-running `build` for packages already recorded as built in this dispatch.
2. Keep per-package verdicts strictly isolated: only record a package after its `build` succeeds (a failing package is never recorded and cannot poison or uncache unrelated passing packages), and preserve `quest test` unit independence.
3. Keep the merge gate (`GITHUB_ACTIONS=true` / clean CI builds) building from scratch with no cross-unit reuse; guard reuse on the local per-dispatch record so stale `dist/` from a previous dispatch is never reused.
4. Add unit tests in `sh/js/workspace.test.py` covering repeated dependency builds within one dispatch, isolated failure verdicts, and clean merge-gate behavior.
5. Measure before and after build script count and wall time using `python3 bench/js-loop.py` and a `flake.nix`-style all-package local dispatch, recording the numbers in PR `## Validation`.

Public API: none. Wire: none.

## Closes

- [#12227](https://github.com/moq-dev/moq/issues/12227)
