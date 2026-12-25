# [XS] Deduplicate flake.lock rust-overlay and move glib into gstreamerDeps

## Goal

Root `flake.nix` follows `quest/rust-overlay` instead of pinning a second
`oxalica/rust-overlay` revision in `flake.lock`, and moves `glib` out of `rustDeps`
into `gstreamerDeps` (only `moq-gst` links GLib), removing a duplicate flake input
and trimming `devShells.ffi` without affecting `cargo upgrade` (`cargo-edit`, used
by `audit-deps`) or `cargo bloat` (`cargo-bloat`, used by `sh/size/collect.sh`).

Non-goals: overriding `swole`'s deliberate non-follow of `quest` (`flake.nix:48`),
removing `cargo-edit` or `cargo-bloat` (both have active callers), or changing
toolchain versions (`1.98.1` / nightly).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ switch root
`flake.nix` to `rust-overlay.follows = "quest/rust-overlay"`, move `glib` from
`rustDeps` to `gstreamerDeps`, and track `swole`'s matching duplicate `rust-overlay`
upstream in [kixel-ai/swole#446](https://github.com/kixel-ai/swole/issues/446)
(rejected: keeping a duplicate root `rust-overlay` and keeping `glib` in `rustDeps`).
Post-interview verification found `cargo bloat` is invoked by `sh/size/collect.sh:11`
and `cargo upgrade` (`cargo-edit`) is invoked by `quest/0.24/audit-deps.md:14`, so
both stay in `rustDeps`.

Implementation:

1. In `flake.nix:36-39`, replace the standalone `rust-overlay` input:
   ```nix
   rust-overlay.follows = "quest/rust-overlay";
   ```
   (Confirm `quest`'s locked `rust-overlay` includes Rust `1.98.1` and nightly
   `2026-10-18`; if `quest`'s pin predates either, bump `quest` first.) Update
   `sh/flake-inputs.test.py` if its synthetic lock shape comments or assertions
   assume a separate root `rust-overlay` node.
2. Move `glib` (`flake.nix:167`) from `rustDeps` into `gstreamerDeps`
   (`flake.nix:110-116`), since `cargo tree --workspace -i glib-sys` confirms only
   `moq-gst` depends on GLib.
3. Run `nix flake lock`, confirm `flake.lock` drops the duplicate `rust-overlay_2`
   node, and verify `nix flake check`, `nix develop .#rs -c true`,
   `nix develop .#ffi -c true`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Hosts

- nix - updates `flake.lock` and evaluates `devShells` and `nix flake check`
