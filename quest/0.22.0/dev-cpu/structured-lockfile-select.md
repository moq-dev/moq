# [M] Structured Cargo.lock and flake.lock diff selection

## Goal

Replace the blunt `ALL`-workspace fallback on `Cargo.lock` and `flake.lock` changes in `sh/rs/select.sh` and `sh/dispatch.sh` with structured lockfile diffing so a single-crate dependency bump selects only the workspace crates depending on the changed third-party packages and a single Nix input bump (such as `quest`) selects only the modules consuming that input.

Non-goals: building a cross-repo AST/tree-sitter semantic diff engine inside `moq` (filed upstream as [kixel-ai/quest#1784](https://github.com/kixel-ai/quest/issues/1784)); skipping full-workspace selection when root workspace settings (`[workspace.lints]`, `[profile.*]`, `rust-toolchain.toml`, `.cargo/`, `.config/hakari.toml`) change.

## Plan

Baseline (2026-12-10 audit):

- In `sh/rs/select.sh:25`, any change to `Cargo.lock` or root `Cargo.toml` prints `ALL`, selecting all 41 workspace crates, all 14,860 tests, all 9 `check rs` compiles, `rs_cross` (macOS/Windows/iOS), `carla_bridge`, and `tooling`. Adding an iOS-only `objc2` dependency to `moq-video` (`#10978`, run `48681438527`) burned **2,354 CPU-s**; bumping `rustls` for `kuic` (`#11260`, run `48662832826`) burned **3,548 CPU-s**.
- In `sh/dispatch.sh:145,177,198,254,266`, `flake.lock` matches `rs_cross` (selecting `ALL` crates), `js` (selecting all 37 JS packages), `flake`, `tooling`, and `quest`. Bumping only the `quest` rev in `flake.lock` (`#11273`, run `48692115962`) burned **787 CPU-s** (339s `rs_cross`, 238s `js`, 118s `tooling`) despite zero changes to `nixpkgs`, `rust-overlay`, `bun`, or Playwright.

Implementation steps:

1. **Structured `Cargo.lock` diffing (`sh/rs/select.sh` + helper script)**:
   - Compare `$BASE:Cargo.lock` (when `$BASE` is a git ref, falling back to `ALL` on `--all`, missing base, or parse failure) against the working tree's `Cargo.lock` by parsing `[[package]]` entries (`name`, `version`, `source`, `checksum`, `dependencies`).
   - Collect the set of third-party package `(name, version)` entries added, removed, or modified.
   - Use `cargo metadata --locked --format-version 1` (resolved graph, offline) to walk reverse dependencies from those changed third-party packages to workspace members, seeding `select.sh` with only the affected workspace crates (plus any crate whose `Cargo.toml` changed) instead of `ALL`.
   - For root `Cargo.toml`: parse `[workspace.dependencies]` vs workspace-global sections (`[profile.*]`, `[workspace.lints.*]`, `[workspace.package]`, `members`, `resolver`). If only `[workspace.dependencies]` entries changed, seed only workspace crates referencing those keys (or let `Cargo.lock` + crate manifests drive it); widen to `ALL` only when workspace-global sections change.
2. **Structured `flake.lock` diffing (`sh/dispatch.sh` + helper script)**:
   - Parse `$BASE:flake.lock` vs working tree `flake.lock` JSON (`nodes`) and compute which top-level root inputs actually changed (`quest`, `swole`, `nixpkgs`, `rust-overlay`, `flake-utils`, etc.).
   - Map changed inputs strictly:
     - `quest` only -> select `quest` (and `flake` / `tooling` only if `quest` CLI behavior in `flake.nix` requires it, never `rs_cross`, `js`, `obs`, or `swift`).
     - `swole` only -> select `bench` and `flake` (never `rs_cross` or `js`).
     - `nixpkgs` / `rust-overlay` / `flake-utils` / unknown input / unparseable diff -> keep existing broad selection (`rs_cross`, `js`, `flake`, `obs`, `swift`, `tooling`).
3. **Tests and verification**:
   - Add unit tests in `sh/rs/select.test.py` and `sh/dispatch-query.test.py` covering single-dep `Cargo.lock` edits, `[workspace.dependencies]`-only root `Cargo.toml` edits, `[profile.dev]` root `Cargo.toml` edits (must widen to `ALL`), `quest`-only `flake.lock` bumps, `swole`-only `flake.lock` bumps, and `nixpkgs` `flake.lock` bumps (must widen).
   - Verify fail-closed behavior: any diff/parse error falls back to `ALL`.
   - Measure before/after CPU-s and selected modules on replayed diffs of `#11273`, `#11260`, and `#10978`.

Public API: none. Wire: none.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [kixel-ai/quest#1784](https://github.com/kixel-ai/quest/issues/1784) - upstream cross-repo semantic diff & blast-radius engine (`quest impact`) that will eventually supersede repo-local selectors
