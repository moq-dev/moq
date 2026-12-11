# Cut development and merge-queue CPU 10x

## Goal

Cut local development (`just check` / `just ci`) and merge-queue (`queue-build.yml`) CPU by ~10x (from ~2,350-3,875 CPU-s on Rust hub/full runs down to ~200-400 CPU-s, and from ~78-787 CPU-s on doc/lockfile PRs down to <15 CPU-s) without weakening test, lint, or cross-platform coverage, while filing cross-repo tooling improvements upstream (`kixel-ai/quest#1784`, `#1785`, `#1786`, and `kixel-ai/swole#311`).

Non-goals: duplicating work already tracked in [dev-loops](/quest/0.22.0/dev-loops/README.md), [prune-tests](/quest/0.22.0/prune-tests/README.md), [swole-test-rollout](/quest/0.22.0/swole-test-rollout.md), [quest-task-cache](/quest/0.22.0/quest-task-cache.md), [kodecs-mpegts](/quest/0.22.x/kodecs-mpegts.md), or [moq-wire-crate](/quest/m3/moq-wire-crate.md); weakening test or lint coverage; or adding speculative parallel merge-queue builds (rejected in [kixel-ai/quest#1754](https://github.com/kixel-ai/quest/pull/1754)).

## Plan

This epic coordinates the unowned `moq`-side CPU reductions identified in the 2026-12-10 audit of Dec 9-11 merge-queue runs (`48690105579` full gate: 3,875 CPU-s / 523s wall; `48662832826` 1-crate `Cargo.lock` PR: 3,548 CPU-s / 842s wall; `48681438527` iOS video + `Cargo.lock`: 2,354 CPU-s / 552s wall; `48692115962` `flake.lock` `quest` bump: 787 CPU-s; `48612643825` 1-file doc PR: 78 CPU-s).

Once all children merge, record a before/after table of merge-queue CPU-seconds and wall-seconds across representative PR archetypes (doc-only, `flake.lock` bump, 1-crate `Cargo.lock` bump, Rust hub PR, and full release gate) in the closing PR.

## Related

- [Local dev-loop and build speed](/quest/0.22.0/dev-loops/README.md) - sibling FFI single-cdylib, incremental JS, layered Nix shells, and fast-linker epic
- [Prune and consolidate redundant unit tests](/quest/0.22.0/prune-tests/README.md) - sibling test-volume pruning epic (including `a_sparse_live_track_keeps_a_bounded_record`)
- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - content-addressed caching for JS, FFI bindings, and repo lints
- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.0/swole-test-rollout.md) - content-addressed Rust test-result caching over `mbx-cache`
- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - extracts the large MPEG-TS engine out of `rs/moq-mux`
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/m3/moq-wire-crate.md) - splits `moq-net` into data model + `moq-wire-lite` + `moq-wire-ietf` + `moq-wire` in `0.23`
