# [XS] Exclude symlinked target and nested worktrees from biome and taplo during local CI

## Goal

Running `just ci` or `just fix` locally never fails or rewrites files inside symlinked mbx `target/` build directories or nested `.worktrees/` / `.claude/worktrees/` checkouts.

Non-goals: changing CI module selection or Biome/Taplo lint rules on tracked repository files.

## Plan

Tracked in [moq-dev/moq#10315](https://github.com/moq-dev/moq/issues/10315), [moq-dev/moq#10373](https://github.com/moq-dev/moq/issues/10373), and [moq-dev/moq#10273](https://github.com/moq-dev/moq/issues/10273).

Two scanner gaps break local parallel `just ci`:
1. **`biome.jsonc` (`#10315`, `#10373`):** `noImportCycles` enables Biome's project scanner, which follows symlinked mbx `target/` trees and walks `target/doc` despite `vcs.useIgnoreFile: true`, failing with `ENOENT` on ephemeral `.tmp*` files or rustdoc directory swaps written by parallel Rust lanes. Add explicit Biome 2 force-ignore exclusions (`!!**/target`, `!!**/.worktrees`, `!!**/.claude/worktrees`) to `biome.jsonc` `files.includes` so Biome never traverses those trees, and test with a symlinked `target` containing mutable `.tmp*` / `target/doc` files.
2. **`.taplo.toml` and `sh/dispatch.sh` (`#10273`):** `.taplo.toml` omits `**/.worktrees/**` and `**/.claude/worktrees/**`, and `sh/dispatch.sh` runs bare `taplo format --check` / `taplo format` instead of passing git-tracked files (`files '*.toml'`), unlike `python`, `nix`, and `justfile` beside it. Add the exclusions in `.taplo.toml` AND switch `sh/dispatch.sh` to `files '*.toml'`.

Public API: none. Wire: none.

## Closes

- [#10315](https://github.com/moq-dev/moq/issues/10315)
- [#10373](https://github.com/moq-dev/moq/issues/10373)
- [#10273](https://github.com/moq-dev/moq/issues/10273)
