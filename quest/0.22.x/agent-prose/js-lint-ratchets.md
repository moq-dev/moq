# [S] Enforce JS polling-interval and external version-branching checks

## Goal

Add a standalone Bun ratchet check (`js/common/no-polling-interval.ts` + `js/common/no-polling-interval.allow`, mirroring `sh/rs/interval.py` and `js/common/no-double-cast.allow`) that blocks unreviewed polling `interval(` / `.interval(` calls, plus a Biome GritQL rule blocking external `"moq-lite-*"` / `"moq-transport-*"` version-string branching in non-test `js/*/src/**` code during `just biome` / `just check` / `just ci`, without placing a shrinking file-exclusion list in `biome.jsonc`.

Non-goals: removing the five existing legitimate periodic reporting/refresh intervals in `js/watch` and `js/publish`; checking `sleep()`-in-loop polling (stays a review check, matching `sh/rs/interval.py`); or changing any public TypeScript API.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` text-debt audit): ✅ enforce JS polling intervals and external version-string branching via automated checks + shrinking allowlist (rejected: Rust-only lints; prose-only rules).

Decided 2026-12-25 (maintainer, `/quest-plan` merge-conflict audit): ✅ move shrinking JS lint allowlists (`no-double-cast`, `no-polling-interval`) out of `biome.jsonc` into Bun ratchet scripts + standalone `.allow` files so removing an exemption never collides in `biome.jsonc` or busts Biome's `full=` / JS task caches (rejected: keeping GritQL file-exclusion lists inside `biome.jsonc`).

Verified baseline on `origin/main` (only 5 non-test files outside `js/clock` and `js/signals` call `interval(`):

- `js/watch/src/echo.ts` (periodic feedback report write)
- `js/watch/src/video/refresh.ts` (periodic video refresh)
- `js/watch/src/ui/stats.ts` (periodic UI stats repaint)
- `js/publish/src/broadcast.ts` (periodic broadcast stats write)
- `js/publish/src/ui/components/stats-tab.ts` (periodic UI stats repaint)

Steps:

1. **Add `js/common/no-polling-interval.ts` and `js/common/no-polling-interval.allow`**:
   - Scan non-test library sources (`js/*/src/**`, excluding `js/clock/src/**`, `js/signals/src/**`, and `**/*.test.ts`) for `interval(` / `.interval(` calls outside comments, failing on any unallowlisted file with a diagnostic pointing to MoQ push state (`AGENTS.md`) and `js/common/no-polling-interval.allow`.
   - Enforce that `js/common/no-polling-interval.allow` stays sorted, points to existing files, and fails if an allowlisted file removes its last `interval(` call so the list ratchets down automatically without touching `biome.jsonc`.
   - Run `bun js/common/no-polling-interval.ts` in `justfile`'s `biome` recipe alongside `bun js/common/no-double-cast.ts`.
2. **Add `js/common/no-external-version-branch.grit`** (zero allowlist):
   - Scope a `biome.jsonc` override to `js/*/src/**` excluding `js/net/**`, `js/qmux/**`, and `**/*.test.ts` (static directory exclusions only, no per-file shrinking list) that flags equality/switch comparisons against `"moq-lite-*"` or `"moq-transport-*"` string literals so protocol-version differences stay inside `@moq/net`.
3. **Add unit tests and wire into checks**:
   - Add focused tests in `js/common/` covering positive matches, ignored test/clock/signals files, and shrinking-allowlist enforcement, and verify `sh/quest-tasks.test.py` and `just ci` pass.

Public API: none. Wire: none.

## Related

- [Shard high-churn JS .api.md snapshots and move shrinking lint allowlists out of biome.jsonc](/quest/0.22.0/dev-velocity/shard-js-api-snapshots-and-lint-allowlists.md) - migrates `no-double-cast` to the same standalone `.allow` pattern
- [Enforce Rust library tokio, size_of, lint-mirror, Version, and Verus checks](/quest/0.22.x/agent-prose/rust-lint-ratchets.md) - Rust counterpart checks
- [Trim root and nested AGENTS.md, REVIEW.md, RELEASE.md, and CONTRIBUTING.md](/quest/0.22.x/agent-prose/trim-instructions.md) - parallel prose cleanup
