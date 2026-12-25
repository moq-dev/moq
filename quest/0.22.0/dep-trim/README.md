# Trim bloated, duplicate, and replaceable dependencies

## Goal

Cut compile time, binary size, lockfile duplication, and maintenance surface across
`moq`'s Rust (`Cargo.toml`/`Cargo.lock`), JS (`package.json`/`bun.lock`), and Nix
(`flake.nix`/`flake.lock`) dependency graphs without breaking public APIs, wire
formats, or runtime behavior.

Non-goals: adding new dependencies to replace hand-rolled code; breaking semver or
wire compatibility; duplicating work already tracked in `/quest/0.23/wgpu-31.md`,
`/quest/0.22.0/dev-velocity/dev-profile-windows-and-js-install.md`,
`/quest/0.24/cade/libretro.md`, `/quest/0.24/kodecs-*.md`,
`/quest/0.24/js-bun-build-dts.md`, or `/quest/0.24/audit-deps.md`.

## Plan

Every child targets one self-contained dependency removal, feature trim, or
consolidation identified in the 2026-12-24 dependency audit and lands independently
in parallel with no cross-child blockers.

Shared verification rules for every child:

- Regenerate affected lockfiles and generated files (`Cargo.lock`, `cargo hakari generate`,
  `just rs cargo-nix`, `bun.lock`, `flake.lock`) and report the observed before/after
  crate, package, or lockfile node count in the PR body.
- Preserve runtime behavior, public APIs (`just api-diff`), and wire compatibility.
- Run `just ci` before pushing.

Public API: none. Wire: none.
