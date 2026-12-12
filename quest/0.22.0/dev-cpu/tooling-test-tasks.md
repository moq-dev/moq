# [M] Cache each repository tooling test by what it reads

## Goal

A local `just check` reuses each `just gh test` tooling test's last pass while the files that test reads are unchanged, instead of caching only a full run (`quest.toml`'s `tooling` task) or rerunning a diff's picks whenever any file in the worktree changes (the `memo` on the `tooling` module in `sh/dispatch.sh`).

Non-goals: changing which tests the merge queue runs; caching in GitHub Actions (owned by [quest-task-cache-remote](/quest/0.22.0/quest-task-cache-remote.md)).

## Plan

Found in [moq-dev/moq#11314](https://github.com/moq-dev/moq/pull/11314): a one-line `sh/text.sh` edit ran 8 s wall and 55 s CPU of tooling tests on a cold run, and `just gh test --all` takes about 173 s wall and 142 s CPU, yet the only cache is a full-tree `tooling` task (hit only when every tooling-scope file is unchanged) and a worktree memo (missed by any edit anywhere).

- Declare each test in `.github/justfile`'s `test` recipe as its own `[tests.tooling-<name>]` task in `quest.toml`, with `paths` naming the scripts it runs and the files it reads (start from `sh/gh/tooling-tests.py`'s sibling and mentions rules, then widen each by tracing its reads), so `quest test` both selects and caches it.
- Replace `sh/gh/tooling-tests.py`, the `tooling` task, and the `tooling` module's `memo` with one `quest test` invocation over those tasks; keep `just gh test` as the menu entry that runs them all.
- Extend `sh/quest-tasks.test.py` so the union of the tasks' inputs still covers the `tooling` module's scope.
- Measure a script-only edit and a warm rerun before and after with `bench/check-cache.sh`.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
