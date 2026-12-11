# [M] Migrate moq merge queue to quest land batch-and-bisect with automatic batch sizing

## Goal

Migrate `moq-dev/moq`'s `main` merge queue from GitHub's native single-PR `merge_queue` (`concurrency 1`) onto `quest land watch`'s batch-and-bisect queue with automatic/adaptive batch sizing (no manual per-repo `--batch-size` tuning), cutting merge-queue CI CPU and drain wall time by `N`x during PR bursts while keeping `main` `queue-build.yml` single-job (preserving shared `target/` and `moq-ffi` builds).

Non-goals: speculative parallel merge-queue builds (rejected in [kixel-ai/quest#1754](https://github.com/kixel-ai/quest/pull/1754)); sharding `main` PR builds across multiple runner slots (which duplicates checkout, Nix eval, and `moq-ffi` work); sharding `release` Gate runs (already owned by [release-checks-fast](/quest/m3/ci/release-checks-fast.md)); weakening `release` full-gate or `api-diff` checks.

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU):

- ✅ Migrate `moq` to `quest land` batch-and-bisect with **automatic/adaptive batch sizing** (e.g. `O(log N)` / queue-depth and failure-rate adaptive, never requiring a manual `--batch-size` knob per repo) once upstream lands, keeping `main` `queue-build.yml` single-job and leaving `release` Gate sharding to [release-checks-fast](/quest/m3/ci/release-checks-fast.md) (rejected: manual fixed `--batch-size`; sharding every `main` PR across 3 runner slots now).

Implementation steps once `kixel-ai/quest#1742` and `#1786` land and the `quest` flake input is bumped:

1. **Protect the exact candidate ref BEFORE enabling self-hosted candidate builds**:
   - Create/update a repository branch ruleset (via `repo-settings` skill) targeting the **exact candidate ref** `refs/heads/quest-queue/main/candidate` (note: GitHub branch rulesets use pathname matching where `refs/heads/quest-queue/**` misses nested slashes like `main/candidate`, so name the exact ref as `repo-settings` does for Quest) so **only** the `quest` App and repository admins can create, update, or delete `refs/heads/quest-queue/main/candidate` (no ordinary writer/contributor can push unreviewed code or poison persistent self-hosted `mbx`/`target/`/`node_modules` caches).
   - Verify the ruleset is active and rejects a push from a writer without bypass to `refs/heads/quest-queue/main/candidate` before landing any workflow change that triggers on it.
2. **Workflow cutover (`queue.yml`, `queue-build.yml`, `.github/actions/rust-cache/action.yml`, `queue-pr.yml`)**:
   - Update `queue.yml` / `queue-build.yml` to trigger on `push` to `refs/heads/quest-queue/main/candidate`, computing `BASE` from `git merge-base origin/main HEAD` (so multi-PR squash chains diff cleanly against the base tip) while keeping `release` merge-commit handling and `api-diff` intact.
   - Update the self-hosted runner guard in `.github/actions/rust-cache/action.yml` explicitly for both the ref and event name: admit `(github.event_name == 'push' && github.ref == 'refs/heads/quest-queue/main/candidate')` alongside the existing `merge_group` + `refs/heads/gh-readonly-queue/...` clause during the expand-before-contract transition, and drop the `merge_group` clause once `main` rulesets cut over (keeping `release`'s clause until `release` cuts over).
   - Keep `queue-build.yml` single-job on `main`.
3. **Ruleset & daemon rollout (expand before contract)**:
   - Update `moq-dev/moq`'s `main` branch ruleset (via `repo-settings` skill) to replace GitHub's native `merge_queue` rule with `quest land`'s gate check + App bypass once the candidate workflow is live on `main`, and retire `queue-pr.yml` once no ruleset requires `Merge queue / CI` on PRs.
4. **Verify**: confirm the `refs/heads/quest-queue/main/candidate` ref protection rejects pushes from writers without bypass, confirm clean single-PR and multi-PR adaptive batch landings, verify culprit bisection on a failing batch without penalizing innocent picks, and record before/after merge-queue CPU-seconds per landed PR.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: ship batch-and-bisect merge queue ([kixel-ai/quest#1742](https://github.com/kixel-ai/quest/issues/1742)) and automatic/adaptive batch sizing ([kixel-ai/quest#1786](https://github.com/kixel-ai/quest/issues/1786)); check that both issues are closed and bump the `quest` input in `flake.lock`

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Fix self-hosted queue cache waste, workspace feature drift, and duplicate Cargo/binding runs](/quest/0.22.0/dev-cpu/queue-cache-and-features.md) - makes single-job `main` runs fast before batching multiplies throughput
- [moq's release checks take about 20 minutes](/quest/m3/ci/release-checks-fast.md) - owns `release` Gate sharding and reusable release-check orchestration
