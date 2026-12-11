# [S] Stop per-package js-check units racing on shared dist/ builds

## Goal

A local `just check` or `just ci` that selects several JS packages passes the `js` module whenever `just js check` passes. Each `quest.toml` `js-check` unit stops rebuilding a dependency's `dist/` while another unit reads or rebuilds it.

## Plan

Found by `just ci` on [moq-dev/moq#11347](https://github.com/moq-dev/moq/pull/11347), whose `package.json` and `bun.lock` edits select every package. Once [moq-dev/moq#11314](https://github.com/moq-dev/moq/pull/11314) routed `check:js` through `quest test --only js-check`, each package runs as its own `python3 sh/js/workspace.py check --units <name>` process, in parallel. In each process, `check_dist` builds the runtime closure it did not select (`scripts("build", missing)` in `sh/js/workspace.py`). As a result, several units run `@moq/net`'s `build` at once into `js/net/dist`, and one deletes `.d.ts` files that another unit's `js/common/constructors.ts` is reading. That fails with `ENOENT: ... js/net/dist/lite/routed.d.ts` and cascades to `@moq/auth`, `@moq/qmux`, `@moq/publish`, `@moq/hang`, `@moq/msf`, `@moq/json`, and `@moq/clock`. `just js check`, a single `--all` process, passed on the same tree. The merge queue runs the module's own command, so it never sees the race.

Make each `dist/` have one writer:
- Build the shared runtime closure once before the units run, through a task dependency or a lock per package build.
- Or have each unit's `check_dist` load unselected dependencies from a dist that nothing rebuilds while units run.

Reproduce first by running `quest test --only js-check --all` against a cold `dist/`.

Public API: none. Wire: none.
