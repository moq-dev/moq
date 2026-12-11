# [S] Skip the cached doc site build after edits that keep declarations

## Goal

A local `just check` after an implementation-only `@moq/signals` edit (emitted declarations unchanged) skips the `moq-doc` site build again, as `sh/js/workspace.py`'s declaration-keyed site cache from [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280) did before the site moved into `quest.toml`'s `js-doc` task in [moq-dev/moq#11314](https://github.com/moq-dev/moq/pull/11314), measured with `bench/js-loop.py --scenarios internal` or `bench/check-cache.sh`, while a declaration change still rebuilds it.

## Plan

`js-doc` runs `workspace.py check --units moq-doc`, which builds no documented package, so `site_key()` hashes their sources and any source edit misses the site cache (about 30 s on macOS). Let the site key name the declarations of documented packages `js-check` rebuilt in the same dispatch run (for example, a list `workspace.py` writes beside its site cache), keeping sources for packages it did not rebuild, so a stale or absent `dist/` never stands in for current sources.

Public API: none. Wire: none.

## Related

- [Rebuild less of the doc site when a package's declarations change](/quest/0.22.0/dev-loops/doc-site-incremental.md) - the remaining cost when declarations do change
