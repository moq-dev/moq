# [S] Fix native Windows just check failures (bench paths, shfmt version, moq_sh file URLs)

## Goal

`just check` passes cleanly on native Windows (Git Bash without Nix) by normalizing POSIX benchmark paths in `bench/compare.py`, converting MSYS `file://` URLs via `cygpath -m` in `infra/moq-sh/install.test.sh`, and skipping mismatched host `shfmt` with a notice outside `CI_STRICT` in `sh/shell.sh` while `CI_STRICT` enforces exact pinned `shfmt`.

Non-goals: installing Nix on Windows, weakening `CI_STRICT` formatting checks, or skipping `shellcheck` on Windows.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [#12428](https://github.com/moq-dev/moq/issues/12428)):
- ✅ Fix all 3 native Windows `just check` failures: normalize benchmark case paths with `as_posix()` in `bench/compare.py`, convert `file://` paths with `cygpath -m` in `infra/moq-sh/install.test.sh`, and skip `shfmt` with a notice outside `CI_STRICT` on version mismatch in `sh/shell.sh` while `CI_STRICT` enforces exact pinned `shfmt` (rejected: failing loud locally on `shfmt` drift, deferring `shfmt`).

Steps:
- `bench/compare.py`: in `cases()` (line 108), replace `str(path.parent.relative_to(run))` with `path.parent.relative_to(run).as_posix()` so case names always use `/` on Windows, verified by `bench/compare.test.py`.
- `infra/moq-sh/install.test.sh`: when `cygpath` is available, convert `$releases` with `cygpath -m` before constructing `file://` URLs (line 82) so native Windows `curl` can open the fake release directory under `/tmp`.
- `sh/shell.sh`: compare `shfmt --version` against the repository's pinned `shfmt` version (sourced from the flake pin or a shared constant verified by CI); when the host `shfmt` version mismatches, fail loud under `CI_STRICT`, and outside `CI_STRICT` emit a clear notice and skip the `shfmt --diff` / `shfmt --write` step (while still running `shellcheck`). Add unit test coverage in `sh/shell.test.py`.
- Verify `just check` passes end-to-end on native Windows (Git Bash without Nix) and `just ci` passes on Linux/macOS with the Nix-pinned `shfmt`.

Public API: none. Wire: none.

## Hosts

- windows - native Windows (Git Bash without Nix) host required to verify `just check` end to end

## Closes

- [#12428](https://github.com/moq-dev/moq/issues/12428)
