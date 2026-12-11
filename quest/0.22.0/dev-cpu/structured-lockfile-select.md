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
   - Build the reverse-dependency map with `cargo metadata --locked --format-version 1` covering the **union of feature sets enabled by the gate** (default features plus `moq-video/capture,openh264`, `moq-audio/capture,playback,plugin-host`, `moq-cli/play,capture,pipewire,pulseaudio,openh264`, `moq-relay/test-support`, `moq-net/async`, and target `required-features`, e.g., `--all-features` on non-fuzz workspace members or explicit gate feature flags) so optional-feature dependencies like `moq-cli`'s `play -> winit` are always visible in the graph.
   - Walk reverse dependencies from every changed third-party package to workspace members (excluding `workspace-hack` indirection so hakari feature-unification edges do not falsely pull in crates that never import the bumped dependency, and resolving removed package IDs against `$BASE`'s metadata graph and added/modified IDs against `HEAD`'s graph), seeding `select.sh` with the affected workspace crates (plus any crate whose `Cargo.toml` changed). **Fail closed**: if any changed third-party package cannot be mapped to at least one workspace crate in its respective resolved graph, fall back to `ALL`. Before committing to the `Cargo.lock` parser, verify via a quick `cargo metadata` replay on `#11260` and `#10978` (excluding `workspace-hack` edges) that the resulting selection narrows meaningfully.
   - For root `Cargo.toml`: parse `[workspace.dependencies]` vs workspace-global sections (`[profile.*]`, `[workspace.lints.*]`, `[workspace.package]`, `members`, `resolver`). If only `[workspace.dependencies]` entries changed, seed only workspace crates referencing those keys (plus `Cargo.lock` seeds); widen to `ALL` whenever workspace-global sections change.
2. **Structured `flake.lock` diffing (`sh/dispatch.sh` + helper script)**:
   - Parse `$BASE:flake.lock` vs working tree `flake.lock` JSON (`nodes`), **resolving all `follows` pointers** (in particular `nixpkgs.follows = "quest/nixpkgs"` in `flake.nix:27`, `rust-overlay/nixpkgs`, and `flake-utils`) to compare each root input's **effective resolved node** (`locked.rev` / `locked.narHash` and transitive followed pins), not merely which top-level node key changed.
   - Map changed effective inputs strictly:
     - `quest` changed **and** resolved `nixpkgs` (and every other followed non-quest input) is identical -> select `quest` only (never `rs_cross`, `js`, `obs`, or `swift`). If bumping `quest` also moved the followed `nixpkgs` node, treat it as a `nixpkgs` bump (full `flake.lock` selection).
     - `swole` changed **and** resolved `nixpkgs` is identical -> select `bench`, `flake`, and the tooling test verifying `flake.lock`'s `swole` rev matches `Cargo.toml`/`Cargo.lock` (even after `tooling` becomes scoped), never `rs_cross` or `js`.
     - Any change to resolved `nixpkgs`, `rust-overlay`, `flake-utils`, any unknown input, or an unparseable diff -> keep **today's full `flake.lock` selection** (every module matching `flake.lock` in `sh/dispatch.sh`, including `cargo_nix`, `quest`, `rs_cross`, `js`, `flake`, `obs`, `swift`, and `tooling`).
3. **Tests and verification**:
   - Add unit tests in `sh/rs/select.test.py` and `sh/dispatch-query.test.py` covering: single-dep `Cargo.lock` edits, optional gate-feature `Cargo.lock` edits (`winit` via `moq-cli/play`), unmappable `Cargo.lock` edits (must fall back to `ALL`), `[workspace.dependencies]`-only vs `[profile.dev]` root `Cargo.toml` edits, `quest`-only `flake.lock` bumps with unchanged `nixpkgs` (narrow) vs `quest` bumps that move followed `quest/nixpkgs` (full `flake.lock` selection including `cargo_nix` and `obs`), `swole`-only `flake.lock` bumps (must include the swole pin-parity check), and `nixpkgs` bumps (full `flake.lock` selection).
   - Measure before/after CPU-s and selected modules on replayed diffs of `#11273`, `#11260`, and `#10978`.

Public API: none. Wire: none.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [kixel-ai/quest#1784](https://github.com/kixel-ai/quest/issues/1784) - upstream cross-repo semantic diff & blast-radius engine (`quest impact`) that will eventually supersede repo-local selectors
