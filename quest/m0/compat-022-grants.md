# [XS] Update wire-compat auth grants for 0.22.0 released binaries

## Goal

`test/interop/compat.sh` tests released `0.22.0` binaries with prefix grants instead of pre-0.22 wildcards so `just test wire-compat` and `Release remeasure` pass on `main`.

Non-goals: retaining pre-0.22 wildcard CLI flags in `moq-cli`.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10870](https://github.com/moq-dev/moq/issues/10870).

`Release remeasure` failed 7 consecutive runs on `main` (most recently run [47716146651](https://github.com/moq-dev/moq/actions/runs/47716146651)) because `test/interop/compat.sh` (lines 73-109) passes pre-0.22 wildcard patterns (`--publish 'video/**'`, `--subscribe '**'`) to `$RELEASED` (`moq-cli-v0.22.0`) and `js-released` (`@moq/auth` `0.22.0`). Since `0.22.0` ships prefix grants and rejects wildcards, `just test wire-compat` exits 2 with `invalid value 'video/**' for '--publish'`.

Steps:
- Update `test/interop/compat.sh` (and `test/interop/compat/claims.ts` / `claims.test.ts` if any pre-0.22 debug-format or wildcard-only checks remain for `0.22.0`) so released `0.22.0` CLI and JS binaries generate, sign, and verify prefix grants (`video` and `''`) matching `current`.
- Verify `just test wire-compat` passes against `0.22.0` binaries and confirm `Release remeasure` turns green after merge.

Public API: none. Wire: none.

## Closes

- [#10870](https://github.com/moq-dev/moq/issues/10870)
