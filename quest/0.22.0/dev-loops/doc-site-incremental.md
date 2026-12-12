# [S] Rebuild less of the doc site when a package's declarations change

## Goal

Cut a local `just js check-changed` after a declaration-changing `@moq/net` edit from about 38 s to under 15 s, measured with `bench/js-loop.py --scenarios dts`, while the site build still renders the full API reference and the merge gate's build fails on every warning it fails on today.

## Plan

Follows [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280), which skips the `moq-doc` site build locally while its inputs and the documented packages' declarations are unchanged. A declaration change still pays the whole build, about 30 s on macOS: the TypeDoc JS reference (`doc/.vitepress/api/index.ts`, about 16 s for 13 packages, cached only by source content), the VitePress bundle (about 9 s), and the Sphinx Python reference (`doc/lib/py/build-api.sh`, about 4.6 s, which reads nothing under `js/` and also fetches Python's intersphinx inventory over the network).

Approach:

1. Reuse the Python reference's output while its inputs are unchanged (`py/`, `uv.lock`, `pyproject.toml`, `doc/lib/py/build-api.sh` and its Sphinx configuration), as the JS reference already reuses its cache, and run it beside the VitePress bundle instead of after it. A reused output skips the intersphinx inventory fetch and its warning, so only builds that render afresh, including the merge gate's, still check it.
2. Profile the TypeDoc reference and render only the packages whose inputs changed, merging the rest from the cache, if TypeDoc's cross-package links allow it; otherwise record why not here.

Public API: none. Wire: none.

## Related

- [Shorten the JS check's critical path](/quest/0.22.0/dev-loops/js-check-critical-path.md) - the remaining cost on edits that keep declarations
