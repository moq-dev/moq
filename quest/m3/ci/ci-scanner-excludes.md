# [XS] Exclude symlinked target and nested worktrees from biome and taplo during local CI

## Goal

Running `just ci` or `just fix` locally never fails or rewrites files inside symlinked mbx `target/` build directories or nested `.worktrees/` / `.claude/worktrees/` checkouts.

Non-goals: changing CI module selection or Biome/Taplo lint rules on tracked repository files.

## Plan

Tracked in [moq-dev/moq#10315](https://github.com/moq-dev/moq/issues/10315) and [moq-dev/moq#10273](https://github.com/moq-dev/moq/issues/10273).

Two scanner gaps break local parallel `just ci`:
1. **`biome.jsonc` (`#10315`):** `noImportCycles` enables Biome's project scanner, which follows symlinked mbx `target/` trees despite `vcs.useIgnoreFile: true` and fails with `ENOENT` on ephemeral `.tmp*` files written by parallel `rs_cross` lanes. Add explicit `!target`, `!.worktrees`, and `!.claude/worktrees` exclusions to `biome.jsonc` `files.includes`, and test with a symlinked `target` pointing to an external directory containing mutable `.tmp*` files.
2. **`.taplo.toml` and `sh/dispatch.sh` (`#10273`):** `.taplo.toml` omits `**/.worktrees/**` and `**/.claude/worktrees/**`, and `sh/dispatch.sh` runs bare `taplo format --check` / `taplo format` instead of passing git-tracked files (`files '*.toml'`), unlike `python`, `nix`, and `justfile` beside it. Add the exclusions in `.taplo.toml` AND switch `sh/dispatch.sh` to `files '*.toml'`.

Public API: none. Wire: none.

## Closes

- [#10315](https://github.com/moq-dev/moq/issues/10315)
- [#10273](https://github.com/moq-dev/moq/issues/10273)
