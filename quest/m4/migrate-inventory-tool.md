# [M] Automate breaking-cut migration inventory and delta generation

## Goal

A repo script generates the package-grouped breaking-PR inventory (and delta since a prior SHA) for each breaking release cut, caching PR metadata locally and failing loudly on missing/truncated PR fetches rather than producing a silently partial list, while keeping human/agent judgment on net migration prose.

Non-goals: reintroducing per-PR `MIGRATE.md` edits or auto-writing final release prose.

## Plan

Tracked in [moq-dev/moq#10252](https://github.com/moq-dev/moq/issues/10252).

`migrate-0.22/README.md` and `quest/m3/release/migrate-audit.md` currently require collecting hundreds of merged PRs manually for each cut and delta pass; `sh/migrate.sh` only guards against premature `MIGRATE.md` edits.

Steps:
- Build a script under `sh/` (with tests under `just gh test`) that walks `origin/release..HEAD` (or `<prev_sha>..HEAD` for deltas), caches fetched GitHub PR metadata locally under `.tmp/` (respecting API limits and erroring loudly if any PR cannot be fetched), and outputs a package-grouped inventory of breaking PRs and `## Impact` sections.
- Validate the generator's output against the checked-in `migrate-0.22/` ledger to confirm completeness.

Public API: none. Wire: none.

## Related

- [Migration audit](/quest/m3/release/migrate-audit.md) - recurring release audit this tool feeds

## Closes

- [#10252](https://github.com/moq-dev/moq/issues/10252)
