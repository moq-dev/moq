# [M] Every release candidate runs moq's release checks

## Goal

Nothing moq publishes ships until `.github/workflows/release-checks.yml` passes on the exact commit that ships. That reusable workflow, which moq owns, runs moq's nightly suites less Interop and the weekly ones ([tiers](/quest/m0/nightly-batch.md)). It adopts [kixel-ai/quest's release candidate checks](https://github.com/kixel-ai/quest/pull/1154) (`quest/m0/ci/release-candidate-checks.md` there). Every release path runs it:

- **A release pull request**, one whose source or target matches `RISK.md`'s `## Releases`: a `main -> release` promotion (the cut), a release-plz PR (`release-plz-*`), or a backport into `release`. When the `release` merge queue picks it, the queue builds it alone as its own candidate and runs `release-checks.yml` on that commit, and `kixel.quest release` passes only when that run passed. In the maintainer's words, "run the nightly after hitting the merge button".
- **A direct cut** (a tag-triggered publisher, or any release workflow's `workflow_dispatch`): the publishing workflow calls `release-checks.yml` on the commit it publishes and publishes only when it passes. moq has no cron cut.

`release-gate.yml`, today's set of optional workflows on PRs into `release`, is deleted: `release-checks.yml` replaces it. No PR into `main` waits on the release checks: release-plz runs only on `release` ([RELEASE.md](/RELEASE.md)).

## Plan

Decided 2026-11-22 (maintainer, `/quest-plan` of the follow-ups of [kixel-ai/kixel.quest#91](https://github.com/kixel-ai/kixel.quest/pull/91)): ✅ release gates, never merge gates (rejected: milestone placement alone, which never stops a cut).

Decided 2026-11-30 (maintainer, cross-repo CI plan): ✅ a red nightly task blocks release until it is fixed, with no quarantine list. Since 2026-12-01 that means a red task in the release checks, run on the candidate itself.

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)), superseding the 2026-11-30 choice that releases publish only a nightly-green `main` commit, and this quest's earlier plan to gate a cut on the latest scheduled run of every workflow:

- ✅ Every release candidate runs the release checks itself, before it ships or lands (rejected: releasing only a commit a scheduled batch found green, which scoped batches carry across commits and a release-plz bump commit or a backport never gets).
- ✅ The release checks are one reusable `release-checks.yml` the repository owns: its nightly suites less Interop and weekly-only suites. Interop is never a release gate, and weekly suites are signal only.
- ✅ Backports into `release` run the release checks in the `release` merge queue, like promotions (superseding the 2026-11-22 rule here that a backport passes). The maintainer: "run the nightly as part of the merge queue? Honestly we should focus on reducing the time it takes; CI shouldn't take longer than 20". [Making the release checks fast](/quest/m0/release-checks-fast.md) does that.
- ✅ Aim the release checks at about 20 minutes, without a hard limit.

What moq has today, and what changes:

- `RISK.md`'s `## Releases` lists source patterns `main` (the cut) and `release-plz-*`, added in the planning PR. A backport's source is any branch, so it is a release only by target. Add `release` as a target selector once Kixel Quest's grammar takes one (kixel-ai/quest's release-candidate-checks quest adds it). Until `release-checks.yml` exists, Kixel Quest's deployed check still reads the latest scheduled runs and posts that verdict on those PRs. No ruleset requires it yet, so it holds nothing.
- `release` has no merge queue: its ruleset requires `Check` and `Release gate` on the PR. Give it a queue that builds each release pick alone. `queue-build.yml` already runs the `main` queue on the `[self-hosted, moq-queue]` runner group. Extend that group's admission to the release-candidate ref shape kixel-ai/quest's quest defines (under `quest-queue/<base>/`), and set the release candidate's build timeout longer than the gate's 80 minutes until the release checks reach their target.
- Direct cuts: every publisher on a tag push (`docker.yml`, `libmoq.yml`, `moq-cli.yml`, `moq-gst.yml`, `moq-relay.yml`, `release-c.yml`, `release-cpp.yml`, `release-dart.yml`, `release-nix.yml`, `release-py-ffi.yml`, `release-shared-ffi.yml`), every publisher on a push to `release` (`release-rs.yml` and the others release-plz drives), and every release workflow's `workflow_dispatch` first calls `release-checks.yml` on its commit. A tag cut from a `release` commit the queue already checked reruns the same tree, which Quest's task-result cache answers from its hits.
- Keep the release dry runs Nightly calls today (`release-*.yml` with `workflow_call`) as members of `release-checks.yml`, since they are how a candidate shows its artifacts still build.
- Required check: `release`'s ruleset requires `kixel.quest release` on the candidate in place of `Release gate`, through dotfiles' `bin/repo-settings`.

Tests: a backport and a promotion into `release` each land only after `release-checks.yml` passes on their candidate; a release-plz PR does too; a red or cancelled run drops the pick; a tag publisher dispatched on a commit whose release checks fail publishes nothing; a PR into `main` that is not a release-plz PR passes `kixel.quest release` at once.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: quest/m0/ci/release-candidate-checks.md lands (the `release` queue's release picks, the candidate ref, and the target selector); check it is deleted on main
