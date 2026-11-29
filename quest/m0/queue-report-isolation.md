# [XS] Drop the queue call's temporary checks: write grant

## Goal

`.github/workflows/queue.yml`'s `build` call grants no `checks: write`, so no queue workflow holds it on the self-hosted runner.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ `main`'s ruleset requires the build job's own `Merge queue / CI` context instead of the self-hosted `report` job's `Queue` (rejected: moving `report` to `ubuntu-latest`; keeping self-hosted `report` with `$HOME` isolation), and `cache-write` drops the stale `gh-readonly-queue/main/*` policy ([moq-dev/moq#9605](https://github.com/moq-dev/moq/pull/9605)). Both shipped: ruleset 2420853 requires only `Merge queue / CI`, `cache-write` admits only `main`, `libmoq-v*`, `moq-cli-v*`, `moq-gst-v*`, and `moq-relay-v*`, and every open PR head into `main` carries a skipped `Merge queue / CI` from GitHub Actions (checked 2026-11-29 against [GitHub's required-check rule](https://docs.github.com/en/pull-requests/how-tos/merge-and-close-pull-requests/troubleshooting-required-status-checks#check-runs-created-with-github_token-stay-expected)). The Stage 2 PR deleted `report` and the `Queue` job from `queue-pr.yml`.

Decided 2026-11-29 (maintainer, /quest-run): ✅ drop `moq-boy-v*` from the `publish` Environment, and make the `release tags` ruleset (25452857) protect `c-v*` and `cpp-v*` (the tags `release-c.yml` and `release-cpp.yml` publish from) and drop the unused `moq-boy-v*` and `moq-c-v*` (applied and checked with `gh api` the same day; rejected: keeping the unused patterns, leaving the ruleset).

Caused by [moq-dev/moq#9659](https://github.com/moq-dev/moq/pull/9659) and [moq-dev/moq#9660](https://github.com/moq-dev/moq/pull/9660).

What remains, once the Stage 2 PR has landed (so `main`'s `queue-build.yml` has no `report` job): delete the `permissions` block and its `TEMPORARY` comment from `queue.yml`'s `build` call, and the matching assertion in `sh/gh/queue.test.ts`. The call kept its `checks: write` grant in Stage 2 because the called `queue-build.yml` is `main`'s copy: until Stage 2 lands, `main`'s `report` job asks its caller's token for `checks: write`, and GitHub refuses to start a run whose called job asks for more, so dropping the grant in the same PR would fail that PR's own merge group.

Verification: `queue.yml` has no `permissions` on `build`, and a merge group through the queue still starts and builds.

Public API: none. Wire: none.
