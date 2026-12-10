# [M] Adopt quest.toml content-addressed task graph for non-Rust checks

## Goal

Add a root `quest.toml` declaring content-addressed `quest test` tasks for `moq`'s non-Rust checks (JS/TS/Bun, Go, C/C++, and repository lints including `markdown`, `shell`, `biome`, `taplo`, `nixfmt`, `justfile`, and tooling tests) so local agent passes cache checks that currently rerun unconditionally and hit the cross-host task cache in `.github/workflows/queue-build.yml` once `kixel-ai/quest` ships remote task caching, while preserving stacked-PR base resolution for any remaining diff-selected modules.

Non-goals: replacing Rust `cargo nextest` / `swole test` execution or retiring Rust `memo` snapshots in `sh/dispatch.sh` (tracked in [swole-test-rollout](/quest/0.22.x/swole-test-rollout.md)); changing merge-queue gate semantics; duplicating self-hosted `mbx` remote caching or unpinning `mbx` 2.0.0.

## Plan

Promoted out of legacy [adopt-swole-runner](/quest/m4/dev-loops/adopt-swole-runner.md) into `0.22.x` alongside [cut-just-check-rust-cpu](/quest/0.22.x/cut-just-check-rust-cpu.md) so polyglot task caching is prioritized ahead of `m4` triage.

Note: [retire-infra-nix](/quest/m3/ci/retire-infra-nix.md) recorded a 2026-11-26 maintainer decision to wait for smaller pilot repositories to prove `quest.toml` before migrating `moq`'s `sh/dispatch.sh` and workflows; the `Maintainer:` wait below settles whether to lift that hold now.

- Author a root `quest.toml` declaring `[tests.<name>]` tasks (and any `[setup.<name>]` prerequisites) for:
  - JS/TS/Bun (`workspace = "js"` covering `bun test`, `tsc`, and package checks),
  - Go (`go/`, declaring `rs/moq-ffi/` and FFI source inputs per `sh/dispatch.sh`),
  - C/C++ (`c/`, `cpp/`, declaring `rs/moq-ffi/` and `rs/libmoq/native-libs/` inputs per `sh/dispatch.sh`),
  - Repository-wide hygiene and tooling lints (`biome` across all tracked files, `markdown`, `shell`, `taplo`, `nixfmt`, `justfile`, and `just gh test`).
- Declare exact `paths`, `inputs`, `exclude`, and `[repo] invalidate_all` / `shell` patterns so unchanged modules skip by content digest while cross-boundary edits (such as lockfiles, `flake.lock`, or FFI crate sources) invalidate every dependent task. Keep a full-tree entry point (`quest test --all` / `just gate`).
- Wire `sh/dispatch.sh` (used by `just check`, `just ci`, and `.github/workflows/queue-build.yml`) to delegate migrated non-Rust modules to `quest test`, keeping `sh/changed.sh`'s explicit PR-base / stacked-PR resolution intact for any remaining diff-selected modules.
- Verify local content-addressed cache hits immediately (`~/.cache/quest/tasks` via `quest test`) and cross-host reuse in `queue-build.yml` once `kixel-ai/quest`'s `quest/m0/ci/task-cache-remote.md` lands and the `quest` flake input is bumped.
- Measure before and after wall and CPU times across (a) a `.md`/script-only edit, (b) a single JS/Go/C++ edit, and (c) a warm cached rerun, and record the numbers in the PR body.

Public API: none. Wire: none.

## Waiting

- Maintainer: lift [retire-infra-nix](/quest/m3/ci/retire-infra-nix.md)'s 2026-11-26 hold ("leave migrating `moq`'s workflows and `sh/dispatch.sh` to `quest.toml` until smaller pilot repos prove the contract first") and start migrating `moq`'s non-Rust checks to `quest.toml` in `0.22.x` now?
  - Start `moq` `quest.toml` migration now (Recommended) - `quest test` local caching already ships in the pinned `quest`, and `moq` has the largest polyglot check overhead across the fleet
  - Keep waiting for smaller pilot repos (`rind`, `kixel.ai`) to prove `quest.toml` first - defers `moq` migration until pilot repos confirm the contract in production
- kixel-ai/quest: ship cross-host task-result sharing ([kixel-ai/quest's `quest/m0/ci/task-cache-remote.md`](https://github.com/kixel-ai/quest/blob/main/quest/m0/ci/task-cache-remote.md)) for merge-queue cross-host reuse (local per-host task caching already ships in the pinned `quest`, so `quest.toml` authoring and local adoption can start once the maintainer wait above clears); check that quest and bump the `quest` input in `flake.lock`

## Related

- [Cut just check Rust CPU: lint-targets, lane oversubscription, memo_key, and CI_STRICT](/quest/0.22.x/cut-just-check-rust-cpu.md) - cuts local and merge-queue Rust check CPU ([#11163](https://github.com/moq-dev/moq/issues/11163))
- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.x/swole-test-rollout.md) - companion Rust ELF test-caching rollout over `mbx-cache`
- [Adopt swole fast linker in moq](/quest/m4/dev-loops/adopt-swole-runner.md) - remaining fast-linker portion of the original dev-loops quest
- [Local dev-loop and build speed](/quest/m4/dev-loops/README.md) - parent dev-loop optimization epic ([#10647](https://github.com/moq-dev/moq/issues/10647))
- [moq-dev/moq#11255](https://github.com/moq-dev/moq/pull/11255) - open PR inheriting runner remote `mbx` cache on self-hosted Linux
- [moq-dev/moq#11203](https://github.com/moq-dev/moq/pull/11203) - open PR unpinning `mbx` 2.0.0 on `main`
- [moq-dev/moq#11204](https://github.com/moq-dev/moq/pull/11204) - open PR unpinning `mbx` 2.0.0 on `release`
