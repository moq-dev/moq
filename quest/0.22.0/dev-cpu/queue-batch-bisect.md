# [M] Migrate moq merge queue to quest land batch-and-bisect with automatic batch sizing

## Goal

Migrate `moq-dev/moq`'s `main` merge queue from GitHub's native single-PR `merge_queue` (`concurrency 1`) onto `quest land watch`'s batch-and-bisect queue with automatic/adaptive batch sizing (no manual per-repo `--batch-size` tuning), cutting merge-queue CI CPU and drain wall time by `N`x during PR bursts while keeping `main` `queue-build.yml` single-job (preserving shared `target/` and `moq-ffi` builds) and sharding full `release` gates across parallel runner slots only if a full `release` gate still exceeds 3 minutes after earlier CPU quests land.

Non-goals: speculative parallel merge-queue builds (rejected in [kixel-ai/quest#1754](https://github.com/kixel-ai/quest/pull/1754)); sharding `main` PR builds across multiple runner slots (which duplicates checkout, Nix eval, and `moq-ffi` work); weakening `release` full-gate or `api-diff` checks.

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU):

- ✅ Migrate `moq` to `quest land` batch-and-bisect with **automatic/adaptive batch sizing** (e.g. `O(log N)` / queue-depth and failure-rate adaptive, never requiring a manual `--batch-size` knob per repo) once upstream lands, keeping `main` `queue-build.yml` single-job and considering parallel sharding only for full `release` gates if still >3 min after earlier CPU reductions (rejected: manual fixed `--batch-size`; sharding every `main` PR across 3 runner slots now).

Implementation steps once `kixel-ai/quest#1742` and `#1786` land and the `quest` flake input is bumped:

1. **Workflow cutover (`queue.yml`, `queue-build.yml`, `queue-pr.yml`)**:
   - Update `queue.yml` / `queue-build.yml` to build `quest-queue/<base>/candidate` chains, computing `BASE` from `git merge-base origin/<base> HEAD` (so multi-PR squash chains diff cleanly against the base tip) while keeping `release` merge-commit handling and `api-diff` intact.
   - Update the self-hosted runner guard in `.github/actions/rust-cache/action.yml` to admit `refs/heads/quest-queue/main/candidate` (and `release` if moved) alongside `refs/heads/gh-readonly-queue/...` during the expand-before-contract transition.
   - Keep `queue-build.yml` single-job on `main`; measure full `release` gate wall time after the preceding `dev-cpu` quests land, and only split `release` into parallel `CHECK_MODULES` jobs (`rs`, `rs_cross+bindings`, `js+lints`) if `release` still exceeds 3 minutes wall.
2. **Ruleset & daemon rollout (expand before contract)**:
   - Update `moq-dev/moq` branch rulesets (via `repo-settings` skill) to replace GitHub's native `merge_queue` rule with `quest land`'s gate check + App bypass once the candidate workflow is live on `main`, and retire `queue-pr.yml` once no ruleset requires `Merge queue / CI` on PRs.
3. **Verify**: confirm clean single-PR and multi-PR adaptive batch landings, verify culprit bisection on a failing batch without penalizing innocent picks, and record before/after merge-queue CPU-seconds per landed PR.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: ship batch-and-bisect merge queue ([kixel-ai/quest#1742](https://github.com/kixel-ai/quest/issues/1742)) and automatic/adaptive batch sizing ([kixel-ai/quest#1786](https://github.com/kixel-ai/quest/issues/1786)); check that both issues are closed and bump the `quest` input in `flake.lock`

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Fix self-hosted queue cache waste, workspace feature drift, and duplicate Cargo/binding runs](/quest/0.22.0/dev-cpu/queue-cache-and-features.md) - makes single-job `main` runs fast before batching multiplies throughput
