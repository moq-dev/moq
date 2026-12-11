# [XS] Clean root clutter and drop behavior-free formatter wrappers

## Goal

Remove root `BREAKING.md` once the `0.22.0` cut ships, move Windows setup (`setup.bat`) out of the repository root, and delete thin formatter wrapper scripts that add zero behavior beyond a single tool invocation once `quest.toml` invokes those formatters directly.

Non-goals: removing per-package `MIGRATE.md` files (used by `release-rust2`), extracting `test/smoke/`, pulling `demo/pub` (and `wrangler`/`workerd`) into the root Bun workspace, deleting platform-aware helpers like `sh/swift/format.sh`, or introducing `treefmt`.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization):

- Formatting: ✅ skip `treefmt` so `quest.toml` owns narrow per-tool content-addressed lint/format tasks compatible with layered `devShells`, and delete only redundant zero-behavior `sh/*format*.sh` wrappers while keeping platform-aware helpers (rejected: adopt `treefmt`; leave all wrappers as-is).
- Root hygiene: ✅ delete root `BREAKING.md` after the `0.22.0` cut (preserved in git history and superseded by per-package `MIGRATE.md`), move `setup.bat` out of root, and keep per-package `MIGRATE.md` + `test/smoke/` in-repo (rejected: leave root as-is).

Steps:

- Once the `0.22.0` cut lands, delete root `BREAKING.md` and update every live reference (including open quest steps such as `0.23` deletions and `retired-names.md`, pointing them at per-package `MIGRATE.md` and keeping historical decision logs intact).
- Move `setup.bat` into `sh/setup.bat` and update references in `doc/setup/dev.md` and `doc/setup/index.md`.
- Once `quest.toml` defines direct formatter tasks, audit each formatter wrapper under `sh/` and delete only wrappers that add no platform detection, exclusion logic, or output comparison beyond a single tool command. Keep `sh/swift/format.sh` (which carries the macOS `xcrun` fallback, Nix `SDKROOT`/`DEVELOPER_DIR` stripping, generated-file exclusion, and `cmp -s` check instead of `swift-format lint`).
- Keep `demo/pub` outside the root Bun workspace (so root `bun install` does not pull `wrangler`/`workerd` into every install, as `sh/js/workers.sh` intends).
- Run `just ci`.

Public API: none. Wire: none.

## Required

- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - owns the per-tool lint/format tasks that replace zero-behavior wrapper scripts
