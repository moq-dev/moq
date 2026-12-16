# [M] Shorten doc-site rebuilds after a public TSDoc edit

## Goal

Cut warm local changed-package JS check turnaround (`just js check-changed`, measured via `bench/js-loop.py --actions check --scenarios public`) after a visible public `@moq/net` TSDoc edit to under 15 s while verifying the edited `Track.Item` comment renders on the output page and preserving cross-package links, workspace merge order, and every TypeDoc and VitePress warning check enforced by the merge gate.

Non-goals: dropping API reference pages, suppressing TypeDoc/VitePress warnings, relaxing cross-package anchor verification, or changing merge-queue policy.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12025](https://github.com/moq-dev/moq/issues/12025). Decided 2026-12-15 (maintainer, `/quest-import`): ✅ pursue both sharing a TypeScript program across TypeDoc package conversions and reusing unchanged VitePress output while preserving merge order, cross-package anchors, and full merge-gate warnings.

Context: on Azure ARM, [moq-dev/moq#11644](https://github.com/moq-dev/moq/pull/11644) brought the internal `dts` scenario to an 11.20 s warm median, while a visible public TSDoc edit (`public` scenario) still took 60.40 s warm because most TypeDoc package conversions re-parse `@moq/net` sources and VitePress still bundles and renders the entire site.

Approach:

1. **Profile separately**: measure TypeDoc conversion (`doc/.vitepress/api/index.ts` and `doc/.vitepress/api/`), VitePress client/SSR bundling, and page rendering separately using `bench/js-loop.py --actions check --scenarios public` before editing.
2. **Share a TypeScript program across TypeDoc conversions**: avoid rebuilding separate TypeScript programs per workspace package during TypeDoc conversion while preserving exact workspace merge order (because cross-package re-export links and anchors depend on merge order).
3. **Reuse unchanged VitePress output**: cache or incrementally reuse unchanged VitePress bundle/page outputs on local checks without hiding broken links, dead anchors, or TypeDoc/VitePress warnings, keeping the uncached `GITHUB_ACTIONS=true` path (`sh/js/workspace.py`, `doc/.vitepress/api/index.ts`) and full merge-gate warning checks intact.
4. **Verify**:
   - Diff rendered output (including cross-package anchors and the edited `Track.Item` comment) against a clean uncached full render (`GITHUB_ACTIONS=true`) to prove equivalence.
   - Re-run `bench/js-loop.py --actions check --scenarios public` warm and record before/after wall and CPU times confirming under 15 s.
   - Verify `doc` tests (`bun test ./.vitepress ./concept/audio-jitter`) and `just ci` pass.

Public API: none. Wire: none.

## Closes

- [#12025](https://github.com/moq-dev/moq/issues/12025)

## Related

- [Shorten the JS check's build-then-report critical path](/quest/0.22.0/dev-loops/js-check-critical-path.md) - sibling JS check critical-path work in this epic
