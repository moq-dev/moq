# [S] Sync standalone Cargo.lock files in Release RS

## Goal

Extend `sh/version.py` and `.github/workflows/release-rs.yml` to sync path-dependent workspace crate versions in standalone `Cargo.lock` files alongside `Cargo.nix` regeneration so `release-plz` PRs pass `--locked` checks without manual lockfile commits, without changing crate versioning policy or relocating `Cargo.nix`.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11132](https://github.com/moq-dev/moq/issues/11132). Placed in `0.22.x` as Wave 1 patch-safe release tooling.

Verified state on `main`:
- `.github/workflows/release-rs.yml:102-123` regenerates `rs/Cargo.nix` on the open `release-plz-*` PR branch and commits only it and `rs/crate-hashes.json`, leaving three standalone lockfiles with path dependencies on workspace crates (`bench/fanout/session/Cargo.lock`, `demo/carla/bridge/Cargo.lock`, `rs/moq-net/verify-verus/Cargo.lock`) on old versions.
- `sh/version.py:204-261` already discovers tracked non-root lockfiles (`standalone_locks(root)`) and rewrites path-dependent `[[package]]` entries (blocks with no `source = `) during a uniform minor cut, but has no subcommand to sync arbitrary per-crate workspace versions produced by `release-plz`.

Implementation guidance:
- Add a reusable offline subcommand to `sh/version.py` (for example `sync-locks`) that discovers all workspace members from the root `Cargo.toml`'s `[workspace].members` (or `cargo metadata --no-deps --format-version 1`) so nested workspace crates such as `rs/kio/macros/Cargo.toml` (`kio-macros`, locked by `rs/moq-net/verify-verus/Cargo.lock`) are included alongside top-level `rs/*/Cargo.toml` members, and updates matching path-dependent `[[package]]` entries in every lockfile returned by `standalone_locks(root)`. Reading workspace member manifests directly avoids requiring Verus or network access for `rs/moq-net/verify-verus`.
- Invoke the subcommand in `.github/workflows/release-rs.yml`'s regeneration step and stage/commit updated standalone `Cargo.lock` files alongside `rs/Cargo.nix` (the `release` backport keeps `nix/Cargo.nix` in its diff and commit pathspecs until a cut brings `rs/Cargo.nix` to `release`).
- Add a unit test for `sh/version.py` verifying per-crate version syncing across standalone lockfiles without modifying external crates (entries with `source = `).
- Note: `.github/workflows/release-rs.yml` runs on `release`, so backport to `release` after landing on `main` (or track the backport at the next additive cut).

Public API: none. Wire: none.

## Closes

- [#11132](https://github.com/moq-dev/moq/issues/11132)
