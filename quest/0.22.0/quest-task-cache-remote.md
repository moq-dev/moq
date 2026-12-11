# [XS] Enable cross-host remote task caching for quest.toml in queue-build.yml

## Goal

Bump the `quest` flake input and enable cross-host `quest test` task-result sharing in `.github/workflows/queue-build.yml` (consuming protected CI passes once `task-cache-remote.md` lands, and sharing local agent <-> self-hosted runner passes over the fast loopback/tailnet HTTP backend once `task-cache-tailnet.md` lands) so unchanged non-Rust checks (JS/TS/Bun, Go, C/C++, and repo lints) hit the cache instead of re-executing.

Non-goals: authoring the initial `quest.toml` or wiring local `quest test` caching (owned by [quest-task-cache](/quest/0.22.0/quest-task-cache.md)); replacing Rust `cargo nextest` / `swole test` caching (owned by [swole-test-rollout](/quest/0.22.0/swole-test-rollout.md)); deploying the tailnet cache server itself (owned by host dotfiles).

## Plan

Split out of [quest-task-cache](/quest/0.22.0/quest-task-cache.md) on 2026-12-10 so local `quest.toml` authoring and per-host caching can ship immediately after the maintainer lifted the pilot-repo hold, leaving only the upstream remote/tailnet cache prerequisites here.

Note: `kixel-ai/quest`'s `quest/m0/ci/task-cache-remote.md` alone lets local agents look up protected CI passes from B2/Cloudflare but does not let local agents upload passes for the merge queue to reuse; local-agent -> merge-queue reuse over loopback/tailnet HTTP requires `kixel-ai/quest`'s `quest/m0/task-cache-tailnet.md` as well (with writer-only upload tokens).

- Once both `kixel-ai/quest`'s `quest/m0/ci/task-cache-remote.md` and `quest/m0/task-cache-tailnet.md` land, bump the `quest` input in `flake.lock`.
- Wire the tailnet/loopback remote task-cache environment in `.github/workflows/queue-build.yml` (matching how `mbx` inherits the self-hosted runner's remote cache, keeping write tokens restricted to trusted writer-authored queue runs).
- Verify both directions (protected CI pass -> local agent hit, and trusted local agent pass -> merge-queue hit over the tailnet backend) and record before/after non-Rust CPU-seconds in `## Validation`.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: ship cross-host task-result sharing ([`quest/m0/ci/task-cache-remote.md`](https://github.com/kixel-ai/quest/blob/main/quest/m0/ci/task-cache-remote.md)) and the loopback/tailnet HTTP backend with trusted writer-agent uploads ([`quest/m0/task-cache-tailnet.md`](https://github.com/kixel-ai/quest/blob/main/quest/m0/task-cache-tailnet.md)); check that both quests are deleted from `kixel-ai/quest`'s `main` and bump the `quest` input in `flake.lock`

## Required

- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - authors the root `quest.toml` and wires local `quest test` execution first

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent CPU-reduction program
