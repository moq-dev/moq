# [S] Replace cargo-shear and cargo-sort with vango lint

## Goal

`moq`'s Rust lint and fix recipes run `vango lint [--fix]` from a pinned `kixel-ai/rust2` flake input instead of `cargo-shear`, `cargo-sort`, and the `cargo metadata | jq` workspace member loop, removing both legacy tools from `flake.nix` while adding path, publish, and `[workspace.dependencies]` checks.

Non-goals: adopting `vango test` (tracked separately) or `rust2-release` (tracked separately).

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11605](https://github.com/moq-dev/moq/issues/11605)):
- ✅ Add a `rust2` flake input once [kixel-ai/rust2#1762](https://github.com/kixel-ai/rust2/pull/1762) merges and swap `cargo-shear` and `cargo-sort` for `vango lint [--fix]` (rejected: keeping `cargo-shear` and `cargo-sort` until `moq` already pins `rust2`).

Guidance:

- Add `rust2` (`github:kixel-ai/rust2`) to `flake.nix` / `flake.lock` to bring `vango` into the dev shell, and drop `cargo-shear` and `cargo-sort` from `flake.nix`.
- Replace `cargo shear --deny-warnings` and `bash sh/rs/sort.sh --check` in `rs/xtask/src/jobs.rs` with `vango lint`, and replace `cargo shear --fix` and `bash sh/rs/sort.sh` in `rs/justfile`'s `fix` recipe with `vango lint --fix`; then delete `sh/rs/sort.sh`, `sh/rs/sort.test.py`, and their `quest.toml` and `sh/gh/test.txt` registrations.
- Ensure local and CI lint runs have unpacked registry crate sources where `vango lint` needs them (e.g. `cargo fetch` / shared Cargo cache for `perf-event2`'s library name), and verify `just rs lint` passes cleanly on a fresh checkout and fails on both a seeded unused dependency and an unsorted manifest.

Public API: none. Wire: none.

## Waiting

- kixel-ai/rust2: [kixel-ai/rust2#1762](https://github.com/kixel-ai/rust2/pull/1762) merges and `vango` is exposed in `rust2`'s flake outputs; check with `gh pr view 1762 -R kixel-ai/rust2 --json state`.

## Closes

- [#11605](https://github.com/moq-dev/moq/issues/11605)

## Related

- [Replace release-plz with rust2-release](/quest/m3/release-rust2.md) - also consumes the `rust2` flake input
- [Dogfood vango on kixel-net and moq-net pure sync tests](/quest/parked/dogfood-vango-sync-tests.md) - later `vango test` adoption
