# [S] Move and remove demo/boy and demo/world from moq in 0.23

## Goal

Remove `demo/boy/` (`@moq/demo-boy`), `rs/moq-boy/` (`moq-boy`, including its `boytacean` Game Boy emulator dependency and Nix package), `demo/world/` (`@moq/demo-world`), and `rs/moq-world/` (`moq-world`) from `moq` once `moq-dev/demos` owns the moved sources and hosted MoQ Boy demo deploy, leaving only minimal `demo/web/` as the local `just` dev harness in `moq-dev/moq`.

Non-goals: creating `moq-dev/demos` or porting the demo sources there from this PR (cross-repository work lands in `moq-dev/demos` first), touching `demo/web/`, or changing `moq` libraries/wire formats.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ move all app demos (`demo/carla`, `demo/boy` + `rs/moq-boy`, and `demo/world` + `rs/moq-world`, plus flagship examples) into a dedicated `moq-dev/demos` repository that builds against published `moq` packages, keeping only `demo/web/` in `moq-dev/moq` (rejected: keeping `demo/boy` and `demo/world` in-repo; splitting `demo/carla` into `moq-dev/carla` separately from `moq-dev/demos`).

[#14606](https://github.com/moq-dev/moq/pull/14606) landed `demo/world` + `rs/moq-world` in `moq` before that move, so they move and leave with `demo/boy` here.

Steps (once `moq-dev/demos` owns `demo/boy` + `rs/moq-boy` with its hosted deployment, and `demo/world` + `rs/moq-world`):

1. Delete `demo/boy/`, `rs/moq-boy/`, `demo/world/`, and `rs/moq-world/` in full.
2. Search the repository (`rg --hidden 'moq-boy|demo/boy|moq-world|demo[/-]world|world-model|just (boy|world)'`) and remove every reference across manifests, scripts, CI, tests, and docs, including root `Cargo.toml`, `Cargo.lock`, `rs/workspace-features/Cargo.toml`, `package.json`, `bun.lock`, `demo/justfile`, root `justfile`, `flake.nix` / `nix/`, `quest.toml`, `sh/dispatch.d/`, `sh/quest-tasks.test.py`, `sh/gh/cache-runtime.sh`, `sh/rs/select.test.py`, `.fallowrc.jsonc`, `js/common/no-double-cast.allow`, `demo/relay/prod.toml`, `.github/workflows/`, and `doc/` / `README.md` (pointing the hosted MoQ Boy source link at `moq-dev/demos`). Exempt legacy URL redirect keys in `doc/worker.ts` (such as `/setup/demo/boy` and `/demo/moq-boy`): preserve or retarget their destinations rather than deleting them so existing external links do not 404. Leave published `MIGRATE.md` sections alone, since `sh/migrate.sh` rejects edits to them.
3. Remove the `world` recipes from `demo/justfile` and the root `justfile`, `demo/world/smoke.ts` from `.fallowrc.jsonc`, and `world` from the `demo/(boy|web|world|carla/web)/` patterns in `sh/dispatch.d/js.sh`, which the search above misses in part.
4. Keep `py/moq-rs/examples/world_model.py`, which is a Python SDK example, and point its track-contract link and the world model links in `doc/bin/demo.md`, `doc/concept/use-case/interactive.md`, and `doc/setup/examples.md` at `moq-dev/demos`.
5. Update or retire any remaining `quest/` references (`quest/0.22.0/release/demos-deploy.md`, `quest/0.24/docs-links-and-cleanup.md`, `quest/0.24/retire-infra-nix.md`).

Validation:

- Run `just gh test`, `quest check --base origin/main`, and `quest gate just ci`.

Public API: none (`moq-boy` and `moq-world` are `publish = false`, `@moq/demo-boy` and `@moq/demo-world` are `private: true`), but the flake drops its `moq-boy` package: say so in the PR's `## Impact` and point users at `moq-dev/demos`. Wire: none.

## Waiting

- Maintainer (action): create `moq-dev/demos`, migrate `demo/boy/` + `rs/moq-boy/`, `demo/world/` + `rs/moq-world/`, and `demo/carla/` (alongside flagship examples) so they build against published `moq` crates/packages, and update `moq.dev`'s hosted demo deploy before deleting them here

## Related

- [Move and remove demo/carla from moq in 0.23](/quest/0.23/remove-demo-carla.md) - sibling demo removal targeting the same `moq-dev/demos` repository
- [moq.dev's hosted demos run the cut](/quest/0.22.0/release/demos-deploy.md) - current hosted deploy steps referencing `demo/boy` and `moq-boy`
