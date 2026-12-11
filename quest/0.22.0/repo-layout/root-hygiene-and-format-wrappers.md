# [XS] Clean root clutter, unify demo/pub lockfile, and drop thin formatter wrappers

## Goal

Remove stale pre-`0.22.0` root clutter (`BREAKING.md`), move Windows setup (`setup.bat`) out of the repository root, bring `demo/pub` into the root Bun workspace so non-infra JS shares one `bun.lock`, and delete thin formatter wrapper scripts once `quest.toml` invokes the formatters directly.

Non-goals: removing per-package `MIGRATE.md` files (used by `release-rust2`), extracting `test/smoke/`, or introducing `treefmt`.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization):

- Formatting: ✅ skip `treefmt` so `quest.toml` owns narrow per-tool content-addressed lint/format tasks compatible with layered `devShells`, and delete redundant thin `sh/*format*.sh` wrappers (rejected: adopt `treefmt`; leave wrappers as-is).
- Root hygiene: ✅ delete stale pre-`0.22.0` `BREAKING.md` (already preserved in git history and superseded by per-package `MIGRATE.md`), move `setup.bat` out of root, and keep per-package `MIGRATE.md` + `test/smoke/` in-repo (rejected: leave root as-is).

Steps:

- Delete root `BREAKING.md` and remove any live references to it (leaving historical decision logs intact).
- Move `setup.bat` into `sh/setup.bat` (or `tools/setup.bat` once `tools/` exists) and update references in `doc/setup/dev.md` and `README.md`.
- Add `demo/pub` to root `package.json` `workspaces`, delete standalone `demo/pub/bun.lock`, update `sh/js/workers.sh` / `sh/js/audit.sh` / `sh/dispatch.sh` (or `quest.toml`) so `demo/pub` is covered as a normal workspace member.
- Once `quest.toml` defines direct formatter tasks, delete thin wrapper scripts that only wrap a single tool invocation (`sh/clang-format.sh`, `sh/kt/format.sh`, `sh/swift/format.sh`, and any single-command `sh/js/biome.sh` wrapper) and wire `just fix` directly to the same tool commands.
- Run `just ci` and `bun install --frozen-lockfile`.

Public API: none. Wire: none.

## Required

- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - owns the per-tool lint/format tasks that replace the thin wrapper scripts
