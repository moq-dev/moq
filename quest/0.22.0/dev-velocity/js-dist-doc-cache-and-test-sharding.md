# [M] Unblock JS dist lane, shard bun tests, and enable CI doc caches

## Goal

`just check` and `just ci` run `test js`, `dead_code`, and `moq-doc` in parallel
instead of serializing behind `lane=js_dist`, shard large Bun test packages
across CPU cores, reuse content-addressed TypeDoc/Sphinx/site caches on
persistent CI runners, and run VitePress `--mpa` on PR/`main` queue checks
while reserving full SPA + `llms` builds for `release` and deploy paths.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ use `--mpa` on PR/`main`
merge-queue runs when doc or public JS API inputs change and keep full SPA +
`llms` validation on `release` / Nightly full-gate / deploy builds (rejected:
keeping full SPA build on every `main` queue run).

In live `release` queue run
([51702554323](https://github.com/moq-dev/moq/actions/runs/51702554323)),
`lane=js_dist` ran **164 s strictly serially**: `check js` (**89 s**, of which
**81.15 s = 91.7%** was `moq-doc:build` while all 26 JS typechecks + 16 package
builds finished in **<=7.15 s**) -> `test js` (**56 s**, dominated by
single-process `@moq/net:test` **55.53 s** across 159 test files and
`@moq/watch:test` **36.86 s** across 52 files) -> `dead_code` (**19 s**).

Implementation:

1. **Unblock `lane=js_dist` (`sh/dispatch.sh:232-238`, `:781-788`)**:
   - Move `test js` off `lane=js_dist`: as `quest.toml:105` documents, JS tests
     run directly from sources and never read `js/*/dist/`. Give JS tests their
     own independent phase/module lane so they run concurrently with `check js`
     and `dead_code` (preserving `sh/js/install.py`'s install lock).
   - Move `moq-doc:build` out of `lane=js_dist` (either as its own `js_doc`
     lane/step after `js/*/dist` or running in parallel with `dead_code` once
     package builds finish) so `dead_code` starts immediately after the ~7 s
     `js/*/dist` builds rather than waiting 81 s for VitePress.
2. **Shard large `bun test` packages (`sh/js/workspace.py:300-316`, `:430-432`)**:
   - For packages whose `test` script runs `bun test` with >=16 test files
     (e.g., `@moq/net`, `@moq/watch`), partition discovered `*.test.ts` files
     deterministically across `min(8, nproc)` parallel `bun test <files...>`
     workers bounded by the existing `slots` semaphore, preserving per-worker
     prefixed output and failure reporting.
   - Respect package-specific `bun test` flags (e.g., `doc/package.json` or any
     preload/config flags) and verify deterministic results with no cross-test
     global leaks.
3. **Re-enable content-addressed caches in CI and use `--mpa` on PR/`main`
   queue**:
   - `sh/js/workspace.py:493-495`: remove the blanket
     `os.environ.get("GITHUB_ACTIONS") == "true"` bypass. Reuse the
     content-addressed `site_key` stamp (stored under `$XDG_CACHE_HOME/moq/` or
     `node_modules/.cache/moq-doc-site`, keyed on build mode `mpa` vs `full` so
     an MPA pass never satisfies a full-build requirement). Run `--mpa` on
     scoped PR/`main` queue checks and full VitePress SPA + `llms` build when
     `--all` / `just gate` (`release` queue, Nightly) or `MOQ_DOC_FULL_BUILD=1`
     is requested.
   - `doc/.vitepress/api/index.ts:314-318`: remove the `GITHUB_ACTIONS ===
     "true"` bypass so CI uses `local()`'s per-package TypeDoc cache under
     `$XDG_CACHE_HOME/moq/api-reference`, and skip redundant TypeScript
     `typecheck()` inside TypeDoc when `scripts("check")` already typechecked
     the packages.
   - `doc/.vitepress/config.ts:84`: remove the `GITHUB_ACTIONS === "true"`
     bypass so persistent runners reuse the content-addressed Sphinx cache.
   - `py/moq-rs/docs/conf.py:58`: vendor Python's `objects.inv` locally (under
     `py/moq-rs/docs/` with a refresh comment) instead of fetching
     `https://docs.python.org/3/objects.inv` over the network during Sphinx
     builds.
4. **Verify**:
   - Measure `check js`, `test js`, and `dead_code` via `quest gate` locally
     and with `GITHUB_ACTIONS=true` (both scoped MPA and `--all` full modes),
     confirming cache hits on unchanged doc inputs and clean invalidation on
     edits.
   - Update and run `just gh test` (including `sh/js/workspace.test.py` and
     `sh/dispatch-query.test.py`).

Public API: none. Wire: none.

## Related

- [#12025](https://github.com/moq-dev/moq/issues/12025) - local site rebuild speed after public TSDoc edits
- [/quest/0.24/js-bun-build-dts.md](/quest/0.24/js-bun-build-dts.md) - migrating JS package builds to `Bun.build({ dts: true })`
