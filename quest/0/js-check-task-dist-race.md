# [S] Stop parallel cached js-check tasks racing on shared dist/

## Goal

A local `just check` or `just ci` whose diff selects many JS packages passes `check js` through the `quest.toml` `js-check` task just as the uncached `just js check` does, without two concurrent `sh/js/workspace.py check --units ...` invocations building the same package's `dist/` at once.

## Plan

Found in [moq-dev/moq#10673](https://github.com/moq-dev/moq/pull/10673): after [moq-dev/moq#11314](https://github.com/moq-dev/moq/pull/11314) cached non-Rust checks through `quest.toml`, `just ci` on a diff touching every `package.json` ran about ten `workspace.py check --units` shards at once. Each shard runs its units' own `build` scripts, and `check_dist()` in `sh/js/workspace.py` also builds the unselected runtime dependencies it loads from `dist/`, so `@moq/net`, `@moq/signals`, `@moq/qmux`, `@moq/json`, and `@moq/publish` builds collided: one shard's `rm -rf dist` removed files another shard's `tsc -b` or `js/common/package.ts` was reading (`ENOENT ... dist/index.d.ts`, `rm: cannot remove 'dist/ietf': Directory not empty`). The uncached `just js check` and `just js test-changed --all` passed on the same tree.

Fix the root cause so each package builds once per run, for example by building shared dependencies once before sharding, or by having one `workspace.py` invocation own every selected unit, rather than adding locks or retries. Verify with a diff that touches every workspace `package.json` and see the old shape fail first.

Public API: none. Wire: none.

## Related

- [js-check-critical-path](/quest/0.22.0/dev-loops/js-check-critical-path.md) - its plan to drop `rm -rf dist` for incremental emit removes half of this race; settle who builds a package's `dist/` consistently with it
