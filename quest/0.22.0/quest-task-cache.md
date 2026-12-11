# [M] Adopt quest.toml content-addressed task graph for non-Rust checks

## Goal

Add a root `quest.toml` declaring content-addressed `quest test` tasks for `moq`'s non-Rust checks (JS/TS/Bun, Go, C/C++, and repository lints including `markdown`, `shell`, `biome`, `taplo`, `nixfmt`, `justfile`, and tooling tests) so local agent passes cache checks that currently rerun unconditionally, while preserving stacked-PR base resolution for any remaining diff-selected modules (cross-host remote task caching in `.github/workflows/queue-build.yml` follows in [quest-task-cache-remote](/quest/0.22.0/quest-task-cache-remote.md)).

Non-goals: replacing Rust `cargo nextest` / `swole test` execution or retiring Rust `memo` snapshots in `sh/dispatch.sh` (tracked in [swole-test-rollout](/quest/0.22.0/swole-test-rollout.md)); changing merge-queue gate semantics; duplicating self-hosted `mbx` remote caching or unpinning `mbx` 2.0.0; wiring cross-host remote task caching before upstream ships it (tracked in [quest-task-cache-remote](/quest/0.22.0/quest-task-cache-remote.md)).

## Plan

Promoted out of [adopt-swole-runner](/quest/0.22.0/dev-loops/adopt-swole-runner.md) so polyglot task caching runs ahead of `m4` triage.

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU): ✅ lift [retire-infra-nix](/quest/m3/ci/retire-infra-nix.md)'s 2026-11-26 hold and start `moq`'s `quest.toml` migration now (alongside immediate `sh/dispatch.sh` diff-scoping in [diff-scoped-lints-and-doc](/quest/0.22.0/dev-cpu/diff-scoped-lints-and-doc.md)), splitting cross-host remote caching into [quest-task-cache-remote](/quest/0.22.0/quest-task-cache-remote.md) so local `quest test` caching ships immediately without waiting on upstream remote caching (rejected: keeping the hold for smaller pilot repos; skipping `sh/dispatch.sh` diff-scoping).

- Author a root `quest.toml` declaring `[tests.<name>]` tasks (and any `[setup.<name>]` prerequisites) for:
  - JS/TS/Bun (`workspace = "js"` covering `bun test`, `tsc`, and package checks),
  - Go (`go/`, declaring `rs/moq-ffi/` and FFI source inputs per `sh/dispatch.sh`),
  - C/C++ (`c/`, `cpp/`, declaring `rs/moq-ffi/` and `rs/libmoq/native-libs/` inputs per `sh/dispatch.sh`),
  - Repository-wide hygiene and tooling lints (`biome` across all tracked files, `markdown`, `shell`, `taplo`, `nixfmt`, `justfile`, and `just gh test`).
- Declare exact `paths`, `inputs`, `exclude`, and `[repo] invalidate_all` / `shell` patterns so unchanged modules skip by content digest while cross-boundary edits (such as lockfiles, `flake.lock`, or FFI crate sources) invalidate every dependent task. Keep a full-tree entry point (`quest test --all` / `just gate`).
- Wire `sh/dispatch.sh` (used by `just check`, `just ci`, and `.github/workflows/queue-build.yml`) to delegate migrated non-Rust modules to `quest test`, keeping `sh/changed.sh`'s explicit PR-base / stacked-PR resolution intact for any remaining diff-selected modules.
- Verify local content-addressed cache hits immediately (`~/.cache/quest/tasks` via `quest test`).
- Measure before and after wall and CPU times across (a) a `.md`/script-only edit, (b) a single JS/Go/C++ edit, and (c) a warm cached rerun, and record the numbers in the PR body.

Public API: none. Wire: none.

## Related

- [Enable cross-host remote task caching for quest.toml in queue-build.yml](/quest/0.22.0/quest-task-cache-remote.md) - enables cross-host tailnet reuse once upstream ships
- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - sibling dev & merge-queue CPU reduction epic
- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.0/swole-test-rollout.md) - companion Rust ELF test-caching rollout over `mbx-cache`
- [Adopt swole fast linker in moq](/quest/0.22.0/dev-loops/adopt-swole-runner.md) - remaining fast-linker portion of the original dev-loops quest
- [Local dev-loop and build speed](/quest/0.22.0/dev-loops/README.md) - parent dev-loop optimization epic ([#10647](https://github.com/moq-dev/moq/issues/10647))
- [moq-dev/moq#11255](https://github.com/moq-dev/moq/pull/11255) - merged PR inheriting runner remote `mbx` cache on self-hosted Linux
- [moq-dev/moq#11203](https://github.com/moq-dev/moq/pull/11203) - open PR unpinning `mbx` 2.0.0 on `main`
- [moq-dev/moq#11204](https://github.com/moq-dev/moq/pull/11204) - open PR unpinning `mbx` 2.0.0 on `release`
