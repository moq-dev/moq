# [S] Enforce full git rev pins and regenerate rs/Cargo.nix on queue drops

## Goal

Every Rust git dependency in the workspace pins a full 40-character commit revision (preventing `crate2nix` hash collisions), and `quest.toml` declares a flake-pinned `[land.generated]` command for `rs/Cargo.nix` only (failing loud if `Cargo.lock`, `rs/crate-hashes.json`, or Hakari would change), so `quest land` repairs stale `rs/Cargo.nix` queue drops without an agent round or custom prefetch machinery.

Non-goals: declaring `Cargo.lock`, `rs/crate-hashes.json`, or `rs/workspace-hack/Cargo.toml` as `[land.generated]` outputs (`Cargo.lock` carries upgrade intent, `rs/crate-hashes.json` changes require a verified git-rev update, and `workspace-hack/Cargo.toml` holds handwritten sections outside the Hakari markers).

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11629](https://github.com/moq-dev/moq/issues/11629)):
- ✅ Enforce full 40-char git rev pins and declare `[land.generated]` for `rs/Cargo.nix` only, failing loud on git-rev hash changes without custom prefetch machinery (rejected: adding custom git-hash invalidation + network-fetch verification for `rs/crate-hashes.json`; closing as not worth it).

Guidance:

- Seven queue drops across six PRs on 2026-12-12–13 came from stale Hakari or `rs/Cargo.nix` output (see [moq-dev/moq#11586](https://github.com/moq-dev/moq/pull/11586) and [moq-dev/moq#11487](https://github.com/moq-dev/moq/pull/11487)); `quest` supports `[land.generated]` via [kixel-ai/quest#1792](https://github.com/kixel-ai/quest/pull/1792).
- **Enforce full 40-char git rev pins**: root `Cargo.toml:231-234` already pins `swole` to a full 40-char `rev` to keep `crate2nix` from reusing stale hashes, but `rs/uniffi-bindgen/Cargo.toml:26` still uses a short `rev = "35209f3"`. Pin every workspace git dependency to a full 40-char `rev` and add a check (in `sh/rs/cargo-nix.sh` or Rust manifest lint) rejecting short git `rev` pins.
- **Declare `[land.generated]` for `rs/Cargo.nix` only in `quest.toml`**: configure a flake-pinned command reusing `sh/rs/cargo-nix.sh` that regenerates `rs/Cargo.nix` from locked inputs and fails loud if `Cargo.lock` or `rs/crate-hashes.json` changes or if `cargo hakari generate --diff` reports stale Hakari output.
- Verify idempotence (clean second pass) and `just rs cargo-nix --check` in a credential-free sandbox.

Public API: none. Wire: none.

## Closes

- [#11629](https://github.com/moq-dev/moq/issues/11629)
