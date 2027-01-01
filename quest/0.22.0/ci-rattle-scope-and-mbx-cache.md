# [M] Scope just rattle-rust to changed crates, fix Rattle mbx cache misses, and stamp rust-miri

## Goal

Cut `check rattle` and `rattle_miri` CPU burn on Rattle PRs (measured at 8,062-9,732 CPU-s / 13-20 min wall for `check rattle` alone on recent ARM64 queue runs `53093144563`, `53085415265`, and `53161581837`) with zero reduction in test coverage:

1. **Diff-scope `just rattle-rust` to reached harnesses:** Allow crate arguments in default mode of `sh/rattle-rust.sh` (reusing the `snek.toml` reachability graph already implemented for `miri`) and have `sh/dispatch.d/rattle.sh` pass the changed Rattle crates instead of compiling and running all 9 standalone harnesses (`parity`, `live_cases`, `cache_cases`, `route_cases`, `bridge_cases`, `ietf_cases`, `lite07_cases`, `lite08_cases`, `moq_host`) in both debug and release on every single-crate Rattle edit.
2. **Eliminate Rattle `mbx` cache misses:** Replace compile-time `include_str!("../../../...")` paths that escape each standalone Rattle `[workspace]` root (`rattle/ietf_cases/tests/vectors.rs:335`, `rattle/lite07_cases/tests/corpus.rs:20`, `rattle/moq_host/tests/vectors.rs:10`) with runtime file reads relative to `CARGO_MANIFEST_DIR` so `mbx` caches every Rattle harness compilation cleanly (zero `mbx[warning]: result was not stored: absolute path has no stable cache mapping` lines).
3. **Stamp `rattle_miri`'s nightly sysroot:** Expose a `rust-miri` legacy package in `flake.nix` and reuse `target/nix-rust-miri` behind a `flake.nix` + `flake.lock` stamp in `sh/rattle-rust.sh` (matching `sh/rs/cross-lint.sh` and `sh/rs/send-depth.sh`), eliminating the uncached `nix build --impure --expr` flake evaluation on every `rattle_miri` invocation.

Non-goals: weakening or moving `rattle_miri` or Rattle release tests out of `just ci` (tracked separately with maintainer decisions in [move heavy strict checks async](/quest/0.22.0/ci-move-heavy-strict-checks-async.md)); changing `snek` MIR verification semantics.

## Plan

Prioritized 2027-01-01 (dev-cycle CPU audit, CPU-hours first): `check rattle` burns 2.2-2.7 CPU-hours per Rattle queue run (and again locally on Linux agents) because touching a single leaf crate such as `rattle/moq_host` rebuilds and tests all 9 harnesses twice (debug + release) while out-of-workspace `include_str!` calls bust `mbx` on the three heaviest harnesses (`moq_host` 5m03s, `lite07_cases` 3m04s, `ietf_cases` 2m44s).

### Steps

1. **Scope `sh/rattle-rust.sh` and `sh/dispatch.d/rattle.sh`:**
  - Permit optional `[CRATE...]` arguments in default mode (`sh/rattle-rust.sh:25`) using the existing `snek.toml` transitive reachability pass so `just rattle-rust moq_host` compiles and runs only `moq_host` (plus `rs/kixel-net`/`rs/moq-net` parity tests only when `parity` or a `ported.txt` crate is reached, and `live_cases` bench only when `live_cases` is reached). Keep zero args (`just rattle-rust`) running all 9 harnesses for `--all` / `just gate`.
  - Update `check_rattle` in `sh/dispatch.d/rattle.sh` to extract changed `rattle/<crate>/` directories from `$selecting` (mirroring `check_rattle_miri`), falling back to unscoped `just rattle-rust` when `--all`, `snek.toml`, `sh/rattle.sh`, `sh/rattle-rust.sh`, `flake.lock` (`rattle2`), or any `ported.txt`-pinned Rust file changed.
  - Keep `quest.toml` task-cache accuracy: either split `[tests.rattle]` into per-harness tasks (plus a fast `rattle_snek` task for `just rattle`) mirroring `[tests.rattle_miri_*]` so a cached pass covers only the harnesses that actually ran, or pass `--no-cache` when scoped. Splitting per-harness tasks also lets local `quest test` cache hits work across leaf Rattle edits; extend `sh/quest-tasks.test.py` accordingly.
2. **Fix `mbx` absolute-path cache misses in Rattle tests:**
  - Audit every `include_str!` / `include_bytes!` across `rattle/` (`rattle/ietf_cases/tests/vectors.rs:335`, `rattle/lite07_cases/tests/corpus.rs:20`, `rattle/moq_host/tests/vectors.rs:10`, and any other `../../../` includes).
  - Switch out-of-workspace fixture includes to `std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("..."))` (ensuring `rattle_miri` either skips filesystem reads under `cfg(miri)` or runs with `-Zmiri-disable-isolation` if Miri executes those vector tests; check existing `cfg(not(miri))` guards in `vectors.rs` and `corpus.rs`).
  - Verify whether any other path inside `rattle/lite07_cases` triggers `mbx[warning]: result was not stored: absolute path has no stable cache mapping: .../rattle/lite0...` (e.g. `snek`-generated source or path deps) and eliminate every remaining warning.
3. **Cache `rattle_miri`'s nightly toolchain resolution:**
  - Export `legacyPackages.${system}.rust-miri` in `flake.nix` (`rust-nightly.override { extensions = [ "miri" "rust-src" ]; }`) alongside `rust-nightly` and `rust-cross`.
  - Replace `sh/rattle-rust.sh:95`'s `nix build --impure --expr ...` with a stamped `target/nix-rust-miri` + `target/nix-rust-miri.stamp` check keyed on `git hash-object flake.nix flake.lock` and the store path, matching `sh/rs/send-depth.sh:41-48`.
4. **Tests & verification:**
  - Add unit tests in `sh/dispatch-query.test.py` and `sh/quest-tasks.test.py` verifying leaf Rattle edits select only their reached harnesses while root `snek.toml` / `ported.txt` / `--all` select all 9.
  - Verify with `just rattle-rust moq_host` that zero `mbx[warning]: result was not stored` warnings appear on a warm run, and report before/after CPU seconds on a leaf Rattle edit (`rattle/moq_host`) and a warm rerun in `## Validation`.

Public API: none. Wire: none.

## Related

- [Move heavy strict checks async out of just ci](/quest/0.22.0/ci-move-heavy-strict-checks-async.md) - maintainer decision on moving `rattle_miri` and Rattle `--release` passes async
- [Generate proof and Miri path selectors in proofs.sh and quest.toml from cargo metadata and snek.toml](/quest/0.23.x/ci-generate-path-selectors.md) - auto-generates per-harness Rattle path closures in `quest.toml`
- [moq-dev/moq#15028](https://github.com/moq-dev/moq/pull/15028) - added `rattle_miri` to `just ci`
