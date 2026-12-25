# [S] Shard high-churn JS .api.md snapshots and move shrinking lint allowlists out of biome.jsonc

## Goal

Eliminate recurring JS merge conflicts in monolithic `js/*/api/*.api.md` snapshots and `biome.jsonc`'s shrinking exclusion lists, and stop removing a JS lint exemption from busting Biome's whole-repo `full=` scan and JS task caches.

Non-goals: changing any exported TypeScript API; adding `[land.generated]` auto-regeneration for `.api.md` files; migrating unrelated Biome formatting/lint rules.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` merge-conflict audit):

- ✅ Shard high-churn JS package `api/*.api.md` snapshots by namespace/module in `js/common/api.ts` symmetrically for both the working tree and `release` baselines so `sh/api-diff` compares like-with-like without collisions (rejected: `[land.generated]` auto-regen; both; leaving monolithic).
- ✅ Move `no-double-cast` (and future shrinking allowlists such as `no-polling-interval`) out of `biome.jsonc` into Bun ratchet scripts + standalone `.allow` files (`js/common/no-double-cast.allow`, mirroring `sh/rs/spawn.allow`) so removing an exemption never edits `biome.jsonc` or busts `biome` `full=` / JS caches (rejected: keeping GritQL file-exclusion lists inside `biome.jsonc`).

Implementation:

1. **Shard high-churn `js/*/api/*.api.md` snapshots in `js/common/api.ts`**:
   - Teach `js/common/api.ts` to emit per-module/namespace `.api.md` files (under `js/<pkg>/api/`, e.g. for `js/net`, `js/hang`, `js/watch`, `js/publish`, and any package with multiple exported submodules/namespaces) with deterministic ordering and stale-shard cleanup on regeneration.
   - Ensure `sh/api-diff` generates both the current checkout and the baseline (`release` / `origin/main`) through the same sharded `js/common/api.ts` renderer so `api-diff` compares identical file layouts cleanly without false diffs when crossing the sharding commit.
   - Regenerate the committed `js/*/api/*.api.md` snapshots and add unit tests covering sharded generation, stale-file cleanup, and symmetric `api-diff` comparison.
2. **Move `no-double-cast` out of `biome.jsonc` into `js/common/no-double-cast.ts` + `js/common/no-double-cast.allow`**:
   - Extract the existing `no-double-cast` exclusion paths from `biome.jsonc` into a sorted, one-path-per-line `js/common/no-double-cast.allow` file.
   - Delete `js/common/no-double-cast.grit` and its override block from `biome.jsonc`.
   - Extend `js/common/no-double-cast.ts` so a single fast Bun pass both (a) rejects `as unknown as` outside comments across **every tracked TS/JS/Vue file Biome covers today** (`**`, including `bench/`, `demo/`, `infra/`, `test/`, and `js/*/bench/`, respecting `.gitignore` / Biome ignores, minus `js/common/no-double-cast.allow`) with the same actionable diagnostic message, and (b) enforces that `js/common/no-double-cast.allow` stays sorted, points to existing files, and fails when an allowlisted file drops its last cast.
   - Ensure `sh/dispatch.sh` runs `js/common/no-double-cast.ts` when `js/common/no-double-cast.*` or JS sources change without marking `js/common/no-double-cast.allow` as a whole-repo `biome.jsonc` / JS-cache invalidator.
   - Add unit tests in `js/common/` covering positive detections, comment ignores, allowlist exemptions, and shrinking-ratchet failures.
3. **Verify**:
   - Confirm `just js api-check`, `just biome`, `sh/api-diff` against `origin/main` (zero public API diff), `just gh test`, and `just ci` pass.

Public API: none. Wire: none.

## Related

- [Enforce JS polling-interval and external version-branching checks](/quest/0.22.x/agent-prose/js-lint-ratchets.md) - follows the same standalone `.allow` ratchet pattern for `no-polling-interval`
- [Split js/net monoliths (track.ts, internal.ts, resume.ts) and co-located tests into cohesive modules](/quest/0.22.0/dev-velocity/split-js-net-monoliths.md) - reduces source/test collisions in `js/net` alongside sharded `js/net/api/`
