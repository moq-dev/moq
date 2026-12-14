# [S] Regenerate rs/Cargo.nix safely on merge-queue drops

## Goal

`sh/rs/cargo-nix.sh` never reuses stale git-crate hashes when a locked git revision changes, and `quest.toml` declares a flake-pinned `[land.generated]` command for `rs/Cargo.nix` (and `rs/crate-hashes.json`) so `quest land` regenerates stale crate2nix plans automatically on merge-queue drops without an agent round.

Non-goals: declaring `Cargo.lock` or `rs/workspace-hack/Cargo.toml` as generated outputs (`Cargo.lock` carries upgrade intent and `workspace-hack/Cargo.toml` contains handwritten sections outside the Hakari markers).

## Plan

- Seven queue drops across six PRs on 2026-12-12–13 came from stale Hakari or `rs/Cargo.nix` output (see [moq-dev/moq#11586](https://github.com/moq-dev/moq/pull/11586) and [moq-dev/moq#11487](https://github.com/moq-dev/moq/pull/11487)); `quest` supports `[land.generated]` via [kixel-ai/quest#1792](https://github.com/kixel-ai/quest/pull/1792).
- **Fix stale git-crate hash reuse first**: replaying `crate2nix 0.15.0 generate` at `f40862351a` with the parent `rs/crate-hashes.json` left `swole` `c294c0a` bound to the previous revision's hash (`1q6cbk29…`) instead of `nix-prefetch-git`'s `1ks77bcs…`, even though a second `--check` pass reported clean. Update `sh/rs/cargo-nix.sh` to invalidate stale `rs/crate-hashes.json` entries by full locked source revision from `Cargo.lock` (or fail loud on unresolvable changed git revisions) before running `crate2nix generate`, and add a regression test comparing the resulting hash against an independent fetch.
- **Declare `[land.generated]` in `quest.toml`**: configure a flake-pinned regeneration command reusing `sh/rs/cargo-nix.sh` for `rs/Cargo.nix` and `rs/crate-hashes.json` that fails loud if `Cargo.lock` would move or if `cargo hakari generate --diff` reports stale Hakari output.
- Verify idempotence (clean second pass) and `just rs cargo-nix --check` in a credential-free sandbox.

Public API: none. Wire: none.

## Closes

- [#11629](https://github.com/moq-dev/moq/issues/11629)
