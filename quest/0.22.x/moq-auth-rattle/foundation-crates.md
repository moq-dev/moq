# [M] Move kio, paths, and kixel_net Rattle foundation crates into moq

## Goal

`rattle/kio`, `rattle/paths`, and `rattle/kixel_net` (`.rt` sources, `specs/`, `proofs/`, `snek.toml`, and committed `mir/` metadata) live canonically in `moq-dev/moq`, pass `snek prove --check` on Linux (`x86_64` and `aarch64`), and have their content-addressed MIR objects uploaded to `https://mir.moq.dev`, ready for `rattle/moq_auth` (and for `kixel-ai/rattle2` to repoint to via pinned `[external.*]` Git dependencies once graduation finishes).

Non-goals: replacing hand-written `rs/kio` or `rs/kixel-net` with Rattle codegen, copying `rattle/record` (bundled built-in by standalone `snek`), or cutting `rs/moq-auth` / `js/auth` over yet.

## Plan

- **Foundation crate set (verified from `kixel-ai/rattle2` `rattle/moq_auth/snek.toml`):**
  - `rattle/kio` (no deps; ports `rs/kio/src/clock/{instant,deadline,wall}.rs`).
  - `rattle/paths` (no deps; ports `rs/kixel-net/src/path/parts.rs` and `rs/moq-auth/src/path/strip.rs`).
  - `rattle/kixel_net` (`deps = ["kio", "paths"]`; ports `rs/kixel-net/src/{auth,identity,node,rate}.rs` and `rs/kixel-net/src/path/{mod,prefix}.rs`).
  - Do not duplicate `rattle/record`; standalone `snek` provides `record` as a built-in toolchain crate so `moq` needs no reverse dependency on `rattle2`.
- **Re-check drift before moving:**
  - At `5f37ac6f4f`, `rs/kio/src/clock/*`, `rs/kixel-net/src/{auth,identity,node,rate}.rs`, `rs/kixel-net/src/path/*`, and `rs/moq-auth/src/path/strip.rs` had zero commits since `rattle2`'s pins (`e54eebe875` / `e0c7a57fbd`). Re-run `git log` on those files against `rattle2`'s pins when starting this quest and reconcile any intervening changes in `.rt` sources and proofs.
- **Copy sources and clean up `rattle2`-only metadata:**
  - Move `src/`, `specs/`, `proofs/`, `snek.toml`, and `mir/{program.sha256,interface.txt,sources.sha256}` (plus `paths/cases.json` if referenced by tests) into `rattle/{kio,paths,kixel_net}/`.
  - Replace `[oracle.files."moq.*"]` external-checkout pins with an in-tree drift check (repointing source-hash pins to the local `rs/kio/src/clock/*`, `rs/kixel-net/src/{auth,identity,node,rate}.rs`, `rs/kixel-net/src/path/*`, and `rs/moq-auth/src/path/strip.rs` files) and include those `rs/` paths in `sh/dispatch.sh`'s `rattle` scope so edits to hand-written `rs/kio` or `rs/kixel-net` cannot silently drift from `rattle/`. Never commit `.mir.zst` blobs into Git; keep committed metadata text-only under `mir/`.
  - Wire `.rt` formatting rules into `flake.nix` / `just fix` if needed so `just check` stays green on `.rt` files.
- **Prove, upload, and verify:**
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`) across `kio`, `paths`, and `kixel_net`.
  - Upload any missing content-addressed MIR objects to `https://mir.moq.dev` via `snek upload` (reading `SNEK_R2_*` from `bws` without printing values) and verify `snek upload --check` and a clean-cache `snek fetch` pass without `gh auth`.
  - Run `just ci` and confirm all checks pass.

Public API: none. Wire: none.

## Required

- [Wire standalone snek toolchain and MIR verification into moq CI](/quest/0.22.x/moq-auth-rattle/toolchain-and-ci.md) - provides root `snek.toml`, `snek` in `flake.nix`, and `sh/dispatch.sh` `rattle` verification

## Related

- [Graduate moq_auth from rattle2 as native Rattle](https://github.com/moq-dev/moq/issues/13783) - parent graduation issue
- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - removes escaped-slash shims in `rs/kixel-net/src/path/mod.rs`, `rs/moq-auth/src/path.rs`, and `js/auth/src/path.ts`

## Hosts

- linux - proving `rattle/{kio,paths,kixel_net}` with bwrap-free `snek-v0.2.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
