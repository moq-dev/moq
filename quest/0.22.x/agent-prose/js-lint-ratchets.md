# [S] Enforce JS polling-interval and external version-branching Biome GritQL rules

## Goal

Add Biome GritQL rules and a shrinking allowlist check (mirroring `js/common/no-double-cast.grit` + `js/common/no-double-cast.ts`) that block unreviewed polling `interval(` / `.interval(` calls and external `"moq-lite-*"` / `"moq-transport-*"` version-string branching in non-test `js/*/src/**` code during `just biome` / `just check` / `just ci`.

Non-goals: removing the five existing legitimate periodic reporting/refresh intervals in `js/watch` and `js/publish`; checking `sleep()`-in-loop polling (stays a review check, matching `sh/rs/interval.py`); or changing any public TypeScript API.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` text-debt audit): ✅ enforce JS polling intervals and external version-string branching via Biome GritQL rules + shrinking allowlist matching `no-double-cast.ts` (rejected: Rust-only lints; prose-only rules).

Verified baseline on `origin/main` (only 5 non-test files outside `js/clock` and `js/signals` call `interval(`):

- `js/watch/src/echo.ts` (periodic feedback report write)
- `js/watch/src/video/refresh.ts` (periodic video refresh)
- `js/watch/src/ui/stats.ts` (periodic UI stats repaint)
- `js/publish/src/broadcast.ts` (periodic broadcast stats write)
- `js/publish/src/ui/components/stats-tab.ts` (periodic UI stats repaint)

Steps:

1. **Add `js/common/no-polling-interval.grit` and `js/common/no-polling-interval.ts`**:
   - Match `interval(...)` and `$obj.interval(...)` in non-test library sources (`js/*/src/**`, excluding `js/clock/src/**`, `js/signals/src/**`, `**/*.test.ts`, and the 5 allowlisted files above) with a diagnostic pointing to MoQ push state (`AGENTS.md`) and the allowlist.
   - Follow `js/common/no-double-cast.ts` to verify the `biome.jsonc` exclusion list stays sorted, points to existing files, and fails if an allowlisted file removes its last `interval(` call so the list ratchets down automatically.
   - Run `bun js/common/no-polling-interval.ts` in `justfile`'s `biome` recipe alongside `bun js/common/no-double-cast.ts`.
2. **Add `js/common/no-external-version-branch.grit`**:
   - Scope a `biome.jsonc` override to `js/*/src/**` excluding `js/net/**`, `js/qmux/**`, and `**/*.test.ts` that flags equality/switch comparisons against `"moq-lite-*"` or `"moq-transport-*"` string literals so protocol-version differences stay inside `@moq/net`.
3. **Add unit tests and wire into checks**:
   - Add focused tests in `js/common/` covering positive matches, ignored test/clock/signals files, and shrinking-allowlist enforcement, and verify `sh/quest-tasks.test.py` and `just ci` pass.

Public API: none. Wire: none.

## Related

- [Enforce Rust library tokio, size_of, lint-mirror, Version, and Verus checks](/quest/0.22.x/agent-prose/rust-lint-ratchets.md) - Rust counterpart checks
- [Trim root and nested AGENTS.md, REVIEW.md, RELEASE.md, and CONTRIBUTING.md](/quest/0.22.x/agent-prose/trim-instructions.md) - parallel prose cleanup
