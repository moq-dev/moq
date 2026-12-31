# [XS] Repository layout, tooling, and boundary cleanup

## Goal

Streamline `moq`'s non-code surface (shared fixtures, test layout, bindings layout, script/justfile sprawl, and root hygiene) without churning `rs/` or `js/` crate paths or duplicating existing dev-loop, `quest.toml`, or `rust2-release` quests.

Once all children merge, verify [doc/setup/repository.md](/doc/setup/repository.md), [README.md](/README.md), [CONTRIBUTING.md](/CONTRIBUTING.md), and [AGENTS.md](/AGENTS.md) reflect the final `vectors/`, `sdk/`, `test/`, `rs/xtask`, and `justfile` layout with no stale path references.

Non-goals: reorganizing `rs/` or `js/` crates into layer subdirectories; adopting `treefmt`; extracting `test/smoke/`; consolidating per-package `MIGRATE.md` files (kept for `release-rust2`); duplicating `quest-task-cache`, the layered devShells from [moq-dev/moq#11284](https://github.com/moq-dev/moq/pull/11284), `release-rust2`, `delete-dart`, `c-retire`, or `retire-infra-nix`. (`cpp/obs/` was extracted in `#11347`, `demo/{boy,carla,vr}` in `#14666`, and `rs/Cargo.nix` was deleted in `b42ed757e6`.)

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization):

- Scope: ✅ targeted tooling, shared plumbing, `vectors/`, `test/`, `sdk/`, root cleanup, and `infra/` extraction (`cpp/obs/` already extracted in `#11347`, `demo/{boy,carla,vr}` already extracted in `#14666`; rejected: full overhaul reorganizing `rs/` and `js/` into layer subdirectories; tooling-only; drop).
- Nix Rust builds: superseded (`rs/Cargo.nix` was deleted in `b42ed757e6`; `nix/crates.nix` uses Cargo directly).
- Formatting: ✅ skip `treefmt` so `quest.toml` owns narrow content-addressed per-tool tasks compatible with layered `devShells` and delete thin `sh/*format*.sh` wrappers (rejected: adopt `treefmt` for formatting only; drop formatting cleanup).
- `test/smoke/` and `MIGRATE.md`: ✅ keep `test/smoke/` in-repo (release cuts update its clients in lockstep) and keep per-package `MIGRATE.md` (relied on by `release-rust2`), while deleting stale pre-`0.22.0` root `BREAKING.md` and moving `setup.bat` out of root (rejected: extract `test/smoke/`; leave root as-is).

Public API: none. Wire: none.

## Related

- [Extract infra/{apt,rpm,go,maven,moq-sh,corpus} to moq-dev/infra](/quest/0.23.x/extract-infra-repo/README.md) - extracts the six package/release-distribution and corpus `infra/` directories into `moq-dev/infra` in `0.23` (replacing the dropped `moq-dev/moq.dev` target)
- [Move root pyproject.toml and uv.lock into sdk/py/](/quest/parked/py-manifest-into-sdk.md) - follow-up after `snek ffi` v2 drops maturin
