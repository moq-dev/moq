# [S] Audit remaining jq callers for --binary and retire the Windows CI jq LF shim

## Goal

Every Windows-runnable script handles `jq --binary` LF output and Windows backslash paths (including `carla_bridge_scope` in `sh/dispatch.sh`), and the Windows CI `jq` LF shim (`.github/actions/just/action.yml` and `.github/justfile`) is removed so CI stops masking local Windows CRLF failures.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12297](https://github.com/moq-dev/moq/issues/12297) (follow-up to [moq-dev/moq#9545](https://github.com/moq-dev/moq/pull/9545) and open PR #12295).

Approach:
- Audit every remaining `jq` caller that can execute under Git Bash on Windows (CI or local), starting with `rs/libmoq/build.sh:78`, `rs/moq-ffi/build.sh:170`, `test/smoke/relays.sh`, `test/smoke/smoke.sh`, `test/smoke/release.sh`, `bench/run.sh`, `infra/go/verify.sh`, plus `rs/justfile:58` and `rs/xtask/src/jobs.rs:95` (also covered by open PR #12295; verify both are migrated before deleting the shim). Add `--binary` to multi-line `jq -r` callers and normalize Windows path separators (`gsub("\\\\"; "/")`, matching `sh/rs/select.sh:57`) wherever `manifest_path` or `workspace_root` is parsed.
- Fix `carla_bridge_scope` (`sh/dispatch.sh:244-255`) to normalize backslashes with `gsub("\\\\"; "/")` before trimming `/Cargo.toml` and joining `workspace_root + "/"` so Windows runs do not miss `rs/` changes.
- Delete the `Make jq write LF` shim step from `.github/actions/just/action.yml:22` and remove the corresponding `action-smoke` jq assertion from `.github/justfile`.
- Add/update shell tests covering CRLF/backslash handling (`sh/gh/` / `just gh test`) and verify the updated scripts on Windows without the shim.

Public API: none. Wire: none.

## Closes

- [#12297](https://github.com/moq-dev/moq/issues/12297)
