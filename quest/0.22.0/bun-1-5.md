# [M] Upgrade Bun to 1.5 and enable incremental bun check

## Goal

`moq` runs on Bun 1.5+ via the bumped `quest` flake input, `@types/bun` is updated to `^1.5.0`, all Bun 1.5 breaking changes are resolved across workspace packages, benches, and tests, and local `bun check` runs incrementally with `-i`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan`):
- Nix pin strategy: ✅ wait for Bun 1.5 in `NixOS/nixpkgs` and bump `kixel-ai/quest`'s `nixpkgs-bun` pin (rejected: overriding `bun` to 1.5.0 directly in `kixel-ai/quest` ahead of nixpkgs).
- Replace `/quest/parked/bun-lint-release.md` with this quest in `0.22.0` and unpark [formatter defaults](/quest/0.22.x/formatter-defaults.md) into `0.22.x` gated on this quest (rejected: keeping `formatter-defaults.md` parked behind `0.24`; committing to Biome without evaluating `bun lint`).
- Incremental typechecking: ✅ enable `bun check -i` as part of this upgrade (rejected: pure version bump without `-i`).

Implementation steps once `kixel-ai/quest` ships Bun 1.5+:
1. Bump the `quest` flake input (`nix flake update quest`) so the dev shell carries Bun 1.5+, update `@types/bun` ranges across workspace `package.json` files to `^1.5.0`, and refresh `bun.lock` (plus standalone `bun.lock` files under `demo/pub/` and `infra/*/` if affected).
2. Audit and fix Bun 1.5 breaking changes ([Bun 1.5 release notes](https://bun.com/blog/bun-v1.5)):
   - `Bun.serve()` and `bun build` now default to production (`NODE_ENV` no longer enables dev mode): check harnesses under `bench/`, `js/*/bench/`, `test/`, and `js/net/src/connection/connect.test.ts` and pass `development: true` / `--development` where dev behavior or source maps are needed.
   - `bun check` now targets TypeScript 7.1 (up from 7.0): fix any newly reported TS 7.1 diagnostics across all `tsconfig.json` projects.
   - `bun test`: verify every `.resolves`, `.rejects`, and async `toThrow()` assertion is `await`ed (they now return promises instead of blocking); verify no tests depend on `setTimeout(fn, 0)` waiting 1 ms or leaked mocks/spies/fake timers between files.
   - Bundler plugins (`bench/browser/build.ts` and any other `Bun.build` plugins): `onResolve` now matches the importer's namespace; omit `namespace` where callbacks must see virtual-module imports.
   - `@types/bun` 1.5: handle `Bun.spawnSync().exitCode` widening to `number | null` across scripts and tests.
3. Enable incremental typechecking (`bun check --no-script -i`) in workspace `check` scripts and `sh/js/workspace.py` (using `--force` or skipping incremental cache only where untrusted/clean-slate checks need it; `*.tsbuildinfo` is already ignored in `.gitignore`).
4. Measure wall time of warm vs cold `just js check` before and after `-i` and record the result in the PR.
5. Verify with `just ci --all` (or the full JS/interop/worklet gates covering changed files).

## Waiting

- kixel-ai/quest: Bun 1.5.0 lands in `NixOS/nixpkgs` (`nixpkgs-unstable`) and [kixel-ai/quest#2226](https://github.com/kixel-ai/quest/issues/2226) bumps `nixpkgs-bun` to Bun 1.5+. Check the issue and `nix flake update quest` once closed.

## Related

- [Adopt formatter defaults after evaluating Bun](/quest/0.22.x/formatter-defaults.md) - unblocked for the `bun lint` + `bun fmt` evaluation once this lands
- [Build all tsc and Vite JS packages with Bun.build dts emit](/quest/0.22.0/js-bun-build-dts.md) - requires Bun 1.5
- [Typecheck remaining JS benches in check scripts](/quest/0.24/bun-check.md) - same `bun check` toolchain
