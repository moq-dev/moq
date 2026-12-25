# [M] Split js/net monoliths (track.ts, internal.ts, resume.ts) and co-located tests into cohesive modules

## Goal

Decompose the top TypeScript merge-conflict magnets in `js/net` (`js/net/src/track.ts`, `js/net/src/internal.ts`, `js/net/src/resume.ts`, and their monolithic co-located test files) into focused submodule files so concurrent `@moq/net` PRs stop colliding in the same files, with zero public API, wire, or runtime behavior changes.

Non-goals: refactoring protocol logic or state machines beyond structural module extraction; changing exported TypeScript types, method signatures, or `api/*.api.md` snapshots; touching unrelated JS packages.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` merge-conflict audit): ✅ include `js/net` monolith and test splits in full decoupling scope (rejected: build/tooling only).

In 90-day merge-conflict archaeology, `js/net/src/track.ts` (~513 KB), `js/net/src/resume.ts` (~250 KB), `js/net/src/internal.ts` (~126 KB), and their giant co-located tests were the highest-churn TypeScript collision magnets and also concentrated test execution into heavy shards.

Implementation:

1. **Split `js/net/src/track.ts` into cohesive submodules under `js/net/src/track/`**:
   - Separate distinct responsibilities into focused sibling modules (such as range/cursor types and helpers, producer/publishing state, consumer/reading state, cache/retention management, and thin re-export barrel `js/net/src/track/index.ts` or `track.ts`) without introducing circular imports (`biome` `noImportCycles` stays green).
   - Because `js/net/package.json` declares `"sideEffects": false` and classes such as `Request` register package-internal constructors on `hooks` via `static {}` blocks, ensure every extracted module that assigns to `hooks` is either directly value-imported by the code invoking those hooks (or wired via explicit factory imports rather than relying on side-effect module evaluation), or explicitly listed in `package.json`'s `sideEffects`.
2. **Split `js/net/src/resume.ts` and `js/net/src/internal.ts` into cohesive submodules**:
   - Extract `js/net/src/resume/` by concern (switch-boundary tracking, copy handoff/backfill, active reader loop) and `js/net/src/internal/` by subsystem while keeping internal imports clean, acyclic, and tree-shake-safe under `"sideEffects": false`.
3. **Split the corresponding monolithic `js/net` test files**:
   - Split `track.test.ts`, `resume.test.ts`, and any companion mega-test files along matching thematic boundaries so parallel bug fixes touch separate test files and Bun test shards balance evenly without dropping or weakening any test case.
4. **Verify**:
   - Confirm `sh/api-diff` reports zero public API changes for `@moq/net` and total executed test count in `js/net` is unchanged.
   - Add or run a bundled tree-shaking check (`bun build` / esbuild bundle exercising `Broadcast` + unpublished `Request` subscription through `hooks`) to prove no `hooks.*` registration is dropped by bundlers under `"sideEffects": false`.
   - Run `just js check`, `just biome`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Isolate @moq/net and @moq/watch test shards](/quest/0.22.0/dev-velocity/js-test-shard-isolation.md) - complementary JS test shard isolation
- [Shard high-churn JS .api.md snapshots and move shrinking lint allowlists out of biome.jsonc](/quest/0.22.0/dev-velocity/shard-js-api-snapshots-and-lint-allowlists.md) - eliminates `js/net/api/` snapshot collisions
