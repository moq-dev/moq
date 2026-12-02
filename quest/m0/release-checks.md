# [L] Every release candidate runs moq's release checks

## Goal

Nothing moq publishes ships until `.github/workflows/release-checks.yml` passes on the exact commit that ships. That reusable workflow, which moq owns, runs the members listed below: moq's nightly suites less Interop, the weekly tier, and emulated legs, each a reusable workflow that Nightly calls too. Every release path runs it:

- **A pull request into `release`**: a `main -> release` promotion (the cut), a release-plz PR, or a backport. `release`'s merge queue builds each one alone as its own candidate and runs `release-checks.yml` on it beside the ordinary gate and kixel-ai/quest's m0 gate (`quest check --release`), so it lands only when all pass. In the maintainer's words, "run the nightly after hitting the merge button".
- **A direct cut** (a tag-triggered publisher, or any release workflow's `workflow_dispatch`): the publish job first looks for a passing `Release checks` check from `release`'s merge queue on the exact SHA it publishes, as a landed candidate has. If there is none, it calls `release-checks.yml` on that commit and runs the m0 gate (`quest check --release`, as the queue does), and publishes only when both pass. A direct cut publishes only a commit that `main` or `release` contains and fails on any other, so the queue's self-hosted runners still build only reviewed code. moq has no cron cut.

`release-gate.yml`, today's set of optional workflows on PRs into `release`, is deleted. No PR into `main` waits on the release checks.

## Plan

Decided 2026-11-22 (maintainer, `/quest-plan` of the follow-ups of [kixel-ai/kixel.quest#91](https://github.com/kixel-ai/kixel.quest/pull/91)): ✅ release gates, never merge gates (rejected: milestone placement alone, which never stops a cut).

Decided 2026-11-30 (maintainer, cross-repo CI plan): ✅ a red nightly task blocks release until it is fixed, with no quarantine list. Since 2026-12-01 that means a red task in the release checks, run on the candidate itself.

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)), superseding the 2026-11-30 choice that releases publish only a nightly-green `main` commit:

- ✅ Every release candidate runs the release checks itself, before it ships or lands (rejected: releasing only a commit a scheduled batch found green, which scoped batches carry across commits and a release-plz bump commit or a backport never gets).
- ✅ The release checks are one reusable `release-checks.yml` the repository owns: its nightly suites less Interop and weekly-only suites. Interop is never a release gate, and weekly suites are signal only.
- ✅ Backports into `release` run the release checks in `release`'s merge queue, like promotions (superseding the 2026-11-22 rule that a backport passes). The maintainer: "run the nightly as part of the merge queue? Honestly we should focus on reducing the time it takes; CI shouldn't take longer than 20". [release-checks-fast](/quest/m3/ci/release-checks-fast.md) does that.
- ✅ Avoid emulation: run each leg on native hardware or move it to a signal tier.

Decided 2026-12-01 (maintainer, [comment](https://github.com/moq-dev/moq/pull/10094#issuecomment-7329210515), recorded in [moq-dev/moq#10141](https://github.com/moq-dev/moq/pull/10141)): ✅ Instructions (the swole instruction count) is a member, counting from its newest tested run to the candidate (rejected: weekly only). [The release count](/quest/m3/landing-counts/release-count.md) adds it once this quest has created `release-checks.yml`; this quest does not wait on it, so the releases checked before the count lands run without Instructions (Agent: breaks the cycle of each requiring the other).

Members, with minutes from Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) and the other 11-30 scheduled runs:

- Gate (26), Features (60+, cancelled; [Features finishes inside its job limit](/quest/m0/nightly/features-limit.md)), and every `Tests` lane but the weekly ones below: doctest, multicast, quic-sim, quic-stress, render-sw, rung-disable, sweep, tsan, uring, v4l2, audio-devices, cli-export, hls-conformance, drain, drill impaired, json-properties, qmux, resume-model, route-race (25), route-sweep (30), `gh test-integration`, and `js worklet-matrix`.
- Platform macOS (79) and Windows (47), X11 (10), C (6), C++ (5), Android's build (4), OBS (10), OBS TSan (12), libmoq C fixtures (11), BBB rendition alignment (8), the Firefox player's media lane (11), audio-replay (1), the Agda route proof (5), and the Verus kio log proof (1).
- api-diff, run with the release kind (below), TS (49), Video (1), and Instructions over its range.
- Released wire compatibility (`just test wire-compat`), moved out of `interop.yml` into a suite of its own.
- The release dry runs: Release FFI (Shared moq-ffi, Go, Kotlin, Dart, Swift, C++ native input), Release Py FFI, Release Dart, Release JS, Release Swift Lib, Release Kotlin lib, libmoq, Release C, Release Cpp, moq-relay, moq-cli, moq-gst, Docker, moq.sh, and io_uring (`uring.yml`). Release Kotlin lib, moq.sh, and io_uring run today only in `release-gate.yml`.

Not members, and why:

- Interop (68), quic-interop (53 to 65), and ietf-conformance (30): Interop never gates.
- Smoke (27): its registry and upstream lanes test what is published and other implementations.
- The emulated legs: `android / Android emulator` (an x86_64 AVD under KVM, 3 min) runs moq-video's MediaCodec tests, and no Android phone is attached to a runner (`just rs android-test` runs on a local one); `runner-vm / check` (a NixOS VM test under qemu, 4 min) tests the runner image, not a candidate. No other leg emulates: the aarch64 Linux legs run on native `ubuntu-24.04-arm`, and the armv7 moq-cli build cross-compiles without running anything.
- Slow signal-only work, weekly in [nightly batch](/quest/m3/ci/nightly-batch.md): TLA+ (72, 46), Audio quality (61), miri (55, 31), fuzz (up to 29 a target), the benches and Benchmark site, `Tests (test route-bench)` (35), `Tests (test steady)` (34), `Tests (test drill-sensitivity)` (19), Rust (27) and JS coverage, the mesh replays (22, 19), and the time-based audits.
- Cache, Shipping sizes, and the OSS scanner build: batch signal.

Agent: released wire compatibility is a member. It checks this tree against moq's own published releases, which `AGENTS.md` requires wire changes to stay compatible with, so it is not the Interop the maintainer excluded.

What moq has today, and what changes:

- Members that are inline jobs of `nightly.yml` today (`gate`, `tests`, `route-proof`, `kio-verify`, `media-firefox`, and the `Nightly` matrix entries above) move into reusable workflows that `nightly.yml` and `release-checks.yml` both call, unless [nightly batch](/quest/m3/ci/nightly-batch.md) already moved them. Smoke and Instructions (`codspeed.yml`) need `workflow_call` for the batches, not here.
- `release` has no merge queue: its ruleset requires `Check` and `Release gate` on the PR. Give it one that builds each candidate alone, as kixel-ai/quest's [main/stable promotion](https://github.com/kixel-ai/quest/blob/7f7bdef44108ff79d1d4b9e10804eb83a43ed44c/quest/m0/ci/release-check-target.md) defines `stable`'s `release-gate` queue (`stable` is the name `release` takes under that contract; this quest keeps whichever name the branch has when it lands). `queue-build.yml` builds `main`'s queue on the `[self-hosted, moq-queue]` runner group, which admits only it and Nightly at `refs/heads/main`. Gate runs there too (`nightly.yml`'s `gate` job, `if: github.ref == 'refs/heads/main'`), so its moved reusable workflow drops that `if` for one admitting Nightly on `main`, a `merge_group` candidate, and a direct cut, and `release-checks.yml` calls it pinned at `@main`, as `queue.yml` calls `queue-build.yml`, so the group admits it by that workflow ref (host configuration in dotfiles). Until release-checks-fast reaches its target, the release checks can take up to Nightly's wall time (142 minutes on 11-30), so set both `release`'s merge-queue status-check timeout (`check_response_timeout_minutes`, through dotfiles' `bin/repo-settings`; main's is 90) and each member's job timeout above it, with time waiting for a runner counted against the queue's window. The queue lands the exact commit it checked.
- The queue runs `quest check --release` on every candidate, kixel-ai/quest's [m0 gate](https://github.com/kixel-ai/quest/blob/7f7bdef44108ff79d1d4b9e10804eb83a43ed44c/quest/m0/ci/m0-gate.md), as the [questline](/quest/README.md) plans.
- Split each publisher into two workflows, so `release-checks.yml` never calls a workflow that calls it back (GitHub rejects a reusable-workflow cycle) and a dry run can never write a registry:
  - a reusable build workflow (`workflow_call` only) that builds and verifies the artifacts and uploads them as workflow artifacts. `release-checks.yml` calls these as its dry-run members, as Nightly calls `release-*.yml` today.
  - a thin publish wrapper on the tag push, the push to `release`, or `workflow_dispatch`, which holds every registry token and write. It keeps each publisher's existing event and ref conditions: a branch dispatch that today builds and skips the tag-only publish job (`release-py-ffi.yml`, `moq-gst.yml`) stays a dry run, and the evidence check and direct-cut gate run only when those conditions select publication. It checks for the queue's `Release checks` evidence on its SHA (a successful `Release checks` check run on that SHA from a `merge_group` run in this repository; a called workflow has no run of its own, so the lookup reads the check, not a workflow run), calls `release-checks.yml` when it is missing, then calls the build workflow and publishes its artifacts. The direct-cut publishers are every tag publisher (`docker.yml`, `libmoq.yml`, `moq-cli.yml`, `moq-gst.yml`, `moq-relay.yml`, `release-c.yml`, `release-cpp.yml`, `release-dart.yml`, `release-nix.yml`, `release-py-ffi.yml`, `release-shared-ffi.yml`), every publisher on a push to `release` (`release-rs.yml` and the others release-plz drives), and every release workflow's `workflow_dispatch`. Reading the evidence keeps a tag on a commit the queue already checked from rerunning the hosted macOS legs.
  - Artifact names carry their purpose (`check-` for a release-checks dry run, `publish-` for the wrapper's own build), so a wrapper that ran the release checks in the same Actions run downloads only its own build's outputs.
  - The wrappers that wait on another release keep their `workflow_run` triggers: `release-py.yml` on Release Py FFI, `release-go.yml` and `release-swift-lib.yml` on Release FFI, and `release-brew.yml` on moq-relay, moq-cli, and moq-gst. They check the evidence against the SHA they build (the triggering run's `head_sha`). Any of them that [Binary release publishers run on their tag](/quest/m3/release-tag-publishers.md) has moved to its tag by then follows the direct-cut rule instead.
- `api-diff.yml` decides between a backport's `--deny` and a promotion's report from the PR's source branch today. A queue candidate and a publish push carry no PR, so `release-checks.yml` takes the release kind (`promotion`, `backport`, or `release-plz`) as an input, which the queue sets from the PR it builds and a direct cut sets from the commit (`promotion` when `main` contains it, `backport` when only `release` does, so a patch's direct cut still runs `--deny`), and passes it to `api-diff.yml`.
- Required check: `release`'s ruleset requires the queue's `Release checks` and the m0 gate in place of `Release gate`, through dotfiles' `bin/repo-settings`.
- Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)): ✅ moq adds no `RISK.md` `## Releases` section (rejected: listing `main` for Kixel Quest's legacy `kixel.quest release` check). Its only reader is that legacy check, which no ruleset requires and which would show red on the cut PR while any scheduled run is red; `release`'s queue picks candidates by target branch, covering cuts, release-plz PRs, and backports, and kixel-ai/quest's `release-check-target` deletes the section once every repository migrates.
- Agent: kixel-ai/quest's contract gives a bump-only release-plz PR a fast path (the gate, a package dry run, and `quest check --release`). This quest follows moq's 2026-12-01 decision that a release-plz PR runs the release checks like any candidate, unless the maintainer adopts the fast path.

Deleting `release-gate.yml` also deletes `sh/gh/ts-paths.py` and its `ts_paths` module in `sh/dispatch.sh`, which guard that file's TS path filters (the release checks run TS on every candidate, so no filter is left to guard; [nightly batch](/quest/m3/ci/nightly-batch.md) gives the TS suite's inputs that guard back), and moves `sh/gh/queue.test.ts`'s `release-gate` assertions to `release-checks.yml`.

Docs the implementing PR updates: `RELEASE.md`'s backport rule (which names the Release gate) and the comments in the workflows `release-gate.yml` calls point at `release-checks.yml` instead.

Tests: a backport and a promotion into `release` each land only after `release-checks.yml` passes on their candidate; a release-plz PR does too; a red or cancelled run drops the pick; a candidate is refused while `main`'s `quest/m0/` holds a quest; a tag publisher dispatched on a commit without passing release checks runs them, and publishes nothing when they fail; a tag on a commit the queue checked publishes without rerunning them; a direct cut of a commit neither `main` nor `release` contains fails before any job reaches a moq-queue runner; Gate runs in both a `release` merge group and a direct cut; a backport that breaks public API fails api-diff in the queue; a PR into `main` runs no release check; `actionlint` accepts the call graph with no cycle.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: `quest/m0/ci/release-check-target.md` lands (`stable`'s `release-gate` merge queue, `quest check --release` on every candidate, and the bump-only classifier); check it is deleted on kixel-ai/quest's main

## Related

- [moq's release checks take about 20 minutes](/quest/m3/ci/release-checks-fast.md) - shards and caches what this runs
- [Nightly batches scoped to what changed](/quest/m3/ci/nightly-batch.md) - calls the same suites as signal
- [The release checks count what no batch has](/quest/m3/landing-counts/release-count.md) - adds the Instructions member
