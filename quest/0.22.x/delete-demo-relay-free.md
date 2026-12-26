# [XS] Delete demo/relay-free

## Goal

Remove `demo/relay-free/` (~5.4k LoC, standalone Cargo and npm workspace with zero downstream consumers) along with its `justfile` recipes, workspace entries, linter entries, and merge-queue build exclusions.

Non-goals: moving or deleting `demo/carla`, `demo/boy`, `rs/moq-boy`, `demo/web`, or any other demo (kept in-repo).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` codebase pruning): ✅ delete `demo/relay-free` (zero downstream consumers) while keeping `demo/carla` and `moq-boy`/`demo/boy` in `moq` (rejected: moving demos to other repositories; keeping `demo/relay-free`).

Steps:

1. Delete `demo/relay-free/`.
2. Remove `relay-free` recipes and references from `justfile:224-225`, `demo/justfile:534-535`, `package.json:59` (and regenerate `bun.lock`), `quest.toml:37,179`, `.fallowrc.jsonc:7`, `.github/workflows/queue-build.yml:101,104`, and any remaining references (`rg 'relay-free'`).
3. Run `just check` and `just biome`.

Public API: none. Wire: none.
