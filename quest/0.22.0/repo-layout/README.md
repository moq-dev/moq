# Repository layout, tooling, and boundary cleanup

## Goal

Streamline `moq`'s non-code surface (shared fixtures, test layout, bindings layout, script/justfile sprawl, and root hygiene) without churning `rs/` or `js/` crate paths or duplicating existing dev-loop, `quest.toml`, `rust2-ffi`, or `rust2-release` quests.

Once all children merge, verify [doc/setup/repository.md](/doc/setup/repository.md), [README.md](/README.md), [CONTRIBUTING.md](/CONTRIBUTING.md), and [AGENTS.md](/AGENTS.md) reflect the final `vectors/`, `sdk/`, `test/`, `tools/xtask`, and `justfile` layout with no stale path references.

Non-goals: reorganizing `rs/` or `js/` crates into layer subdirectories; replacing `crate2nix` / `rs/Cargo.nix`; adopting `treefmt`; extracting `demo/carla`, `rs/moq-boy`/`demo/boy`, or `test/smoke/`; consolidating per-package `MIGRATE.md` files (kept for `release-rust2`); duplicating `quest-task-cache`, `nix-shells-and-hakari`, `ffi-exporter`, `release-rust2`, `delete-dart`, `c-retire`, or `retire-infra-nix`.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization):

- Scope: ✅ targeted tooling, shared plumbing, `vectors/`, `test/`, `sdk/`, root cleanup, and `infra/` + `cpp/obs/` extractions (rejected: full overhaul reorganizing `rs/` and `js/` into layer subdirectories and revisiting `demo/carla`/`moq-boy`; tooling-only; drop).
- Nix Rust builds: ✅ keep `crate2nix` and `rs/Cargo.nix` for per-crate Nix caching on `nix.moq.dev` (rejected: replace with `crane`).
- Formatting: ✅ skip `treefmt` so `quest.toml` owns narrow content-addressed per-tool tasks compatible with layered `devShells` and delete thin `sh/*format*.sh` wrappers (rejected: adopt `treefmt` for formatting only; drop formatting cleanup).
- `test/smoke/` and `MIGRATE.md`: ✅ keep `test/smoke/` in-repo (release cuts update its clients in lockstep) and keep per-package `MIGRATE.md` (relied on by `release-rust2`), while deleting stale pre-`0.22.0` root `BREAKING.md` and moving `setup.bat` out of root (rejected: extract `test/smoke/`; leave root as-is).

Public API: none. Wire: none.

## Related

- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - owns non-Rust task selection and caching that `tools/xtask` complements
- [Layered Nix devShells and workspace-hack diet](/quest/0.22.0/dev-loops/nix-shells-and-hakari.md) - owns `flake.nix` devShell layering
- [Delete experimental Dart and Flutter bindings](/quest/0.22.0/delete-dart.md) - removes `dart/` before bindings move under `sdk/`
- [Move root pyproject.toml and uv.lock into sdk/py/](/quest/0.24/py-manifest-into-sdk.md) - follow-up after `ffi-exporter` drops maturin
- [Move remaining infra/ workers and bucket configs to moq-dev/moq.dev](/quest/0.24/extract-infra-to-moq-dev.md) - moves `infra/` once `retire-infra-nix` lands
- [Extract cpp/obs/ into moq-dev/ingest](/quest/0.24/extract-obs-to-ingest.md) - moves `obs/` once `cpp-release` publishes `moq-cpp` archives
