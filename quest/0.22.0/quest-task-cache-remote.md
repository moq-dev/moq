# [XS] Enable cross-host remote task caching for quest.toml in queue-build.yml

## Goal

Bump the `quest` flake input and enable cross-host `quest test` task-result sharing over the tailnet cache in `.github/workflows/queue-build.yml` so local agent passes on non-Rust checks (JS/TS/Bun, Go, C/C++, and repo lints) are reused directly by the merge queue without re-executing unchanged tasks.

Non-goals: authoring the initial `quest.toml` or wiring local `quest test` caching (owned by [quest-task-cache](/quest/0.22.0/quest-task-cache.md)); replacing Rust `cargo nextest` / `swole test` caching (owned by [swole-test-rollout](/quest/0.22.0/swole-test-rollout.md)).

## Plan

Split out of [quest-task-cache](/quest/0.22.0/quest-task-cache.md) on 2026-12-10 so local `quest.toml` authoring and per-host caching can ship immediately after the maintainer lifted the pilot-repo hold, leaving only the upstream remote-cache wait here.

- Once `kixel-ai/quest`'s `quest/m0/ci/task-cache-remote.md` lands, bump the `quest` input in `flake.lock`.
- Wire the tailnet remote task-cache config/env into `.github/workflows/queue-build.yml` (matching how `mbx` inherits the self-hosted runner's remote cache).
- Verify a local `quest test` pass produces a cross-host cache hit in a merge-queue run and record before/after non-Rust CPU-seconds in `## Validation`.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: ship cross-host task-result sharing ([kixel-ai/quest's `quest/m0/ci/task-cache-remote.md`](https://github.com/kixel-ai/quest/blob/main/quest/m0/ci/task-cache-remote.md)); check that the quest is deleted from `kixel-ai/quest`'s `main` and bump the `quest` input in `flake.lock`

## Required

- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - authors the root `quest.toml` and wires local `quest test` execution first

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent CPU-reduction program
