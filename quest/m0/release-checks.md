# [M] Every release candidate runs moq's release checks

## Goal

Nothing moq publishes ships until `.github/workflows/release-checks.yml` passes on the exact commit that ships. That reusable workflow, which moq owns, runs exactly the release-check suites [nightly batch](/quest/m0/nightly-batch.md) lists: moq's nightly suites less Interop and the weekly ones. It adopts [kixel-ai/quest's release candidate checks](https://github.com/kixel-ai/quest/pull/1154) (`quest/m0/ci/release-candidate-checks.md` there). Every release path runs it:

- **A release pull request**, one whose source or target matches `RISK.md`'s `## Releases`: a `main -> release` promotion (the cut), a release-plz PR (`release-plz-*`), or a backport into `release`. When the `release` merge queue picks it, the queue builds it alone as its own candidate and runs `release-checks.yml` on that commit, beside the ordinary gate, and `kixel.quest release` passes only when that run passed. In the maintainer's words, "run the nightly after hitting the merge button".
- **A direct cut** (a tag-triggered publisher, or any release workflow's `workflow_dispatch`): the publish job first looks for a passing `kixel.quest release` check on the exact SHA it publishes, as a landed release candidate has, issued by the Kixel Quest App's ID and naming a passing `Release checks` run on that SHA, as kixel-ai/quest's quest requires. A check name alone proves nothing. If there is none, it calls `release-checks.yml` on that commit and publishes only when it passes. moq has no cron cut.

`release-gate.yml`, today's set of optional workflows on PRs into `release`, is deleted: `release-checks.yml` replaces it. No PR into `main` waits on the release checks: release-plz runs only on `release` ([RELEASE.md](/RELEASE.md)).

## Plan

Decided 2026-11-22 (maintainer, `/quest-plan` of the follow-ups of [kixel-ai/kixel.quest#91](https://github.com/kixel-ai/kixel.quest/pull/91)): ✅ release gates, never merge gates (rejected: milestone placement alone, which never stops a cut).

Decided 2026-11-30 (maintainer, cross-repo CI plan): ✅ a red nightly task blocks release until it is fixed, with no quarantine list. Since 2026-12-01 that means a red task in the release checks, run on the candidate itself.

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)), superseding the 2026-11-30 choice that releases publish only a nightly-green `main` commit, and this quest's earlier plan to gate a cut on the latest scheduled run of every workflow:

- ✅ Every release candidate runs the release checks itself, before it ships or lands (rejected: releasing only a commit a scheduled batch found green, which scoped batches carry across commits and a release-plz bump commit or a backport never gets).
- ✅ The release checks are one reusable `release-checks.yml` the repository owns: its nightly suites less Interop and weekly-only suites. Interop is never a release gate, and weekly suites are signal only.
- ✅ Backports into `release` run the release checks in the `release` merge queue, like promotions (superseding the 2026-11-22 rule here that a backport passes). The maintainer: "run the nightly as part of the merge queue? Honestly we should focus on reducing the time it takes; CI shouldn't take longer than 20". [Making the release checks fast](/quest/m0/release-checks-fast.md) does that.
- ✅ Aim the release checks at about 20 minutes, without a hard limit.

Agent: released wire compatibility (`just test wire-compat`, today a step of `interop.yml`) becomes its own release-check suite. It checks this tree against moq's own published releases, which `AGENTS.md` requires wire changes to stay compatible with, so it is not the Interop the maintainer excluded.

What moq has today, and what changes:

- `RISK.md`'s `## Releases` lists source patterns `main` (the cut) and `release-plz-*`, added in the planning PR. A backport's source is any branch, so it is a release only by target. Add `release` as a target selector, and scope the source patterns to same-repository PRs into `release`, once Kixel Quest's grammar takes them (kixel-ai/quest's release-candidate-checks quest adds the target selector). Until then a fork's `main` also matches, and Kixel Quest's deployed check still reads the latest scheduled runs and posts that verdict on matching PRs. No ruleset requires `kixel.quest release` yet, so neither holds anything.
- `release` has no merge queue: its ruleset requires `Check` and `Release gate` on the PR. Give it a queue that builds each release pick alone. `queue-build.yml` already runs the `main` queue on the `[self-hosted, moq-queue]` runner group. Trigger it and extend that group's admission to the release-candidate refs, `quest-release/<base>/`, as kixel-ai/quest's quest defines them, with the release candidate running the ordinary gate and `release-checks.yml` together. Set the release candidate's build timeout longer than the gate's 80 minutes until the release checks reach their target. A release candidate lands by fast-forward to its exact SHA, so the commit `release` holds is the one checked.
- Split each publisher into two workflows, so `release-checks.yml` never calls a workflow that calls it back (GitHub rejects a reusable-workflow cycle) and a dry run can never write a registry:
  - a reusable build workflow (`workflow_call` only) that builds and verifies the artifacts and uploads them as workflow artifacts. `release-checks.yml` calls these as its dry-run members, as Nightly calls `release-*.yml` today.
  - a thin publish wrapper on the tag push, the push to `release`, or `workflow_dispatch`, which holds every registry token and write. It checks for the `Release checks` evidence above, calls `release-checks.yml` when it is missing, then calls the build workflow and publishes its artifacts. The direct-cut publishers are every tag publisher (`docker.yml`, `libmoq.yml`, `moq-cli.yml`, `moq-gst.yml`, `moq-relay.yml`, `release-c.yml`, `release-cpp.yml`, `release-dart.yml`, `release-nix.yml`, `release-py-ffi.yml`, `release-shared-ffi.yml`), every publisher on a push to `release` (`release-rs.yml` and the others release-plz drives), and every release workflow's `workflow_dispatch`. Reading the evidence keeps a tag on a commit the queue already checked from rerunning the hosted macOS legs.
  - Artifact names carry their purpose (`check-` for a release-checks dry run, `publish-` for the wrapper's own build), so a wrapper that ran the release checks in the same Actions run downloads only its own build's outputs and the two uploads never collide.
  - The wrappers that wait on another release keep their `workflow_run` triggers: `release-py.yml` on Release Py FFI, `release-go.yml` and `release-swift-lib.yml` on Release FFI, and `release-brew.yml` on moq-relay and moq-cli, so a cut that changes a wrapper and its FFI still publishes the wrapper once the FFI ships. Those wrappers check the release evidence against the SHA they build (the triggering run's `head_sha`), not the triggering event's.
- `api-diff.yml` decides between a backport's `--deny` and a promotion's report from the PR's source branch today. A queue candidate and a publish push carry no PR, so `release-checks.yml` takes the release kind (`promotion`, `backport`, or `release-plz`) as an input, which the queue sets from the PR it builds and a direct cut sets to `promotion`, and passes it to `api-diff.yml`.
- Required check: `release`'s ruleset requires `kixel.quest release` on the candidate in place of `Release gate`, through dotfiles' `bin/repo-settings`.

Docs the implementing PR updates: `RELEASE.md`'s backport rule (which names the Release gate) and the comments in the workflows `release-gate.yml` calls point at `release-checks.yml` instead.

Tests: a backport and a promotion into `release` each land only after `release-checks.yml` passes on their candidate; a release-plz PR does too; a red or cancelled run drops the pick; a tag publisher dispatched on a commit without passing release checks runs them, and publishes nothing when they fail; a tag on a commit the queue checked publishes without rerunning them; a backport that breaks public API fails api-diff in the queue; a PR into `main` that is not a release-plz PR passes `kixel.quest release` at once; `actionlint` accepts the call graph with no cycle.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: quest/m0/ci/release-candidate-checks.md lands (the `release` queue's release picks, the candidate ref, and the target selector); check it is deleted on main
