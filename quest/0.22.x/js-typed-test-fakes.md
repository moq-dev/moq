# [M] Replace repeated JS double-cast test fakes with typed fakes and a ratchet check

## Goal

The most repeated JS test fakes (`WebTransport`, `HTMLElement`, `AudioData`, and global `gc` / `measure` test hooks) live as typed builders inside existing packages (`js/common` and owning packages' `*.test-util.ts` modules, with no new one-off package), and a Biome GritQL / ratchet check prevents new `as unknown as` double casts from entering TypeScript tests and benches beyond a checked-in exclusion list that shrinks as remaining fakes migrate.

Non-goals: creating a new `js/test-fakes` package (per `AGENTS.md`), rewriting all ~132 existing files in one PR, or changing runtime production code.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11947](https://github.com/moq-dev/moq/issues/11947)): ✅ add typed test-fake builders inside existing packages (`js/common` / owning packages' `*.test-util.ts`) + add a Biome GritQL / ratchet check preventing new `as unknown as` casts (rejected: creating a new one-off `js/test-fakes` package; lint-only without builders; closing).

Guidance:

1. **Typed fake builders in existing packages**:
   - Place shared cross-package test-fake helpers in `js/common/` (or package-local `*.test-util.ts` when a fake only serves one package, mirroring existing `js/stats/src/defined.test-util.ts`), keeping package boundaries modular per `AGENTS.md`:
     - `WebTransport` fake builder (used repeatedly across `js/net/src/{open,request-deadline,auth_session}.test.ts`, `js/net/src/lite/{routed,subscriber}.test.ts`, and `js/net/bench/{watches,watches-browser,routed-claims}.ts`).
     - `HTMLElement` / custom-element DOM stub helper (used in `js/watch/src/{media,element}.test.ts`, `js/watch/src/text/grid.test.ts`, `js/watch/src/ui/components/hidden-indicator.test.ts`, and `js/publish`).
     - `AudioData` fake builder (used in `js/publish/src/audio/{capture,encoder}.test.ts`).
     - Typed `globalThis` declaration / helper for `gc` and `measure` (used in `js/signals/src/index.test.ts` and benches).
   - Implement the real interface (or an explicit `Pick<...>` / narrow interface at the consumer boundary) so any interface change fails at compile time instead of being masked by `as unknown as`.
   - Migrate the recently added / highest-frequency call sites named in [#11947](https://github.com/moq-dev/moq/issues/11947) onto the new builders so the baseline starts lower than today.
2. **Biome GritQL / ratchet check (`js/common/no-double-cast.grit`, `biome.jsonc`)**:
   - Prefer Biome's native GritQL plugin (`js/common/no-double-cast.grit`, matching `$x as unknown as $t`, mirroring `js/common/no-bun-sleep.grit` and `js/common/no-drive-expect.grit`) enabled via `biome.jsonc` `overrides` (with negated globs for still-unmigrated files) over a custom numeric-baseline ratchet script. That avoids extra `sh/js/biome.sh` plumbing and `sh/gh/test.txt` / `quest.toml` scripts, preserves `sh/js/biome.sh`'s diff-scoped `--files=LIST` execution, and surfaces IDE diagnostics directly.
   - Cover all TypeScript test/bench/app roots (`js/**`, `test/interop/clients/js/**`, `test/smoke/**`, `demo/**`, `bench/browser/**`) in the override scope (with explicit exclusions only for unmigrated files) so double casts cannot simply migrate outside `js/`.
   - Give the diagnostic an actionable message: point callers to the typed fake builders in `js/common` / `*.test-util.ts` or boundary parsing.
3. **Verification**:
   - Verify the ratchet/lint fails when a new `as unknown as` cast is added to a test file (reproducing the proof in [#11947](https://github.com/moq-dev/moq/issues/11947) with a synthetic cast or [#11756](https://github.com/moq-dev/moq/pull/11756)'s diff) and passes once replaced with a typed fake.
   - Run `just check` across the touched JS packages and tooling tests (`just gh test`).

Public API: none (test utilities and lint checks only). Wire: none.

## Closes

- [#11947](https://github.com/moq-dev/moq/issues/11947)
