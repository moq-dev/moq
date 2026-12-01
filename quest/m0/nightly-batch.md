# [S] Adopt Quest's shared nightly batch and nightly-green check

## Goal

moq adopts the two reusable pieces [kixel-ai/quest's nightly-batch](https://github.com/kixel-ai/quest/pull/1150) ships (`quest/m0/ci/nightly-batch.md` there):

- **Batch:** `nightly.yml` is moq's one nightly entry workflow. It runs every 6 hours and calls the other scheduled suites (Interop, Video, TS, Smoke, Instructions, and Cache) as reusable workflows, which drop their own `schedule` triggers. Its batch step cancels the run when the newest scheduled run that tested anything already tested `main`'s current commit, so a skip never ends green or counts as tested. Otherwise the run tests the commits since then and writes that range to the job summary.
- **Nightly-green:** every release path publishes only a `main` commit on which that entry workflow's tests ran and passed: the `main -> release` promotion, release-plz on `release`, the tag-triggered publishers (`moq-ffi-v*`, `cpp-v*`, and the rest), and every release workflow's `workflow_dispatch`. moq has no cron cut today. Any it gains takes the newest nightly-green commit.

## Plan

Decided 2026-11-30 (maintainer, cross-repo CI plan, kixel-ai/quest#1150):

- ✅ 6-hour cadence for every repository now, moq included while its nightly is red (rejected: moving each repository once its nightly is green; waiting for Kixel Quest's own coalescing).
- ✅ A red nightly task blocks release, with no quarantine list (rejected: a reviewed quarantine list; auto-quarantine).
- ✅ Every release path ships only a nightly-green `main` commit (rejected: a `release` branch everywhere; gating only repositories that have one).
- ✅ One entry workflow per repository, calling the other suites, so every suite tests the same commit. Separately batched workflows would almost never all pass on one commit, which would block every release.

This replaces the 2026-11-30 agent recommendation of a new `batch.yml` coordinator. The shared batch step's skip cancels its own run instead of copying the last batch's verdict, which also settles the review finding that an idle tick could hide a Cache-stage failure or outlive a successful retry. The same decision puts every scheduled suite in the batch, Smoke's registry channels and Nightly's audits included, so the earlier question of which ones keep a daily clock is settled. `main` changed on 29 of the last 31 nights, so they still run about daily. The weekly GStreamer CI image and Smoke toolchain update are updaters that open PRs, not test suites, so they keep their own weekly schedule.

Guidance for moq:

- `nightly.yml` already runs on `schedule` with `workflow_call`. Change its cron to every 6 hours and its concurrency to `cancel-in-progress: false`, as the shared piece requires, so a run longer than 6 hours coalesces. Interop, Video, and TS already take `workflow_call`; Smoke, Instructions (`codspeed.yml`), and Cache need it. Only the batch job gets `actions: write`.
- Cache runs first, and the batch passes the commit Cache published to its Smoke (see [Cache warms once per batch](/quest/m3/ci/cache-per-batch.md)).
- Nightly and Instructions each upload an artifact named `kixel-metrics`. In one run the later upload replaces the earlier, so give each a distinct `kixel-metrics-<suffix>` name, which Kixel Quest reads as separate reports.
- `sh/gh/previous-nightly.sh` picks the paired benchmark base from the latest scheduled `nightly.yml` run. Make it skip cancelled (skipped) runs, and check that the first batch pairs against the last pre-batch Nightly.
- The promotion is gated by Kixel Quest's `kixel.quest release` check on its head, the promoted `main` commit ([release-check](/quest/m3/release-check.md)). A publishing workflow on `release` or a tag runs the shared nightly-green step on the `main` commit it ships. A `release` commit passes when its tree equals a nightly-green `main` commit (kixel-ai/quest#1150's rule for promotions), and a dispatch on any other commit fails.

Tests: on the real surface, a second scheduled run with `main` unchanged cancels itself, the job summary names the batch range, a release workflow dispatched on a red commit fails, and a promotion PR waits while the latest batch is red.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: quest/m0/ci/nightly-batch.md lands; check it is deleted on main
- Maintainer: a `release` backport publishes a commit that is on no `main` commit's tree, so "only nightly-green `main` commits" would hold every backport, while the 2026-11-22 [release-check](/quest/m3/release-check.md) decision lets a backport pass, since a serious fix should not wait on an unrelated red `main`. Do backports wait for nightly-green?
  - Backports pass (Recommended) - keeps the 2026-11-22 rule. A backport carries one reviewed fix, and holding it behind any red suite on `main` delays security and crash fixes for unrelated breaks.
  - Backports wait - every published commit traces to a green batch, at the cost of holding serious fixes while `main` is red.

## Related

- [Cache warms once per batch](/quest/m3/ci/cache-per-batch.md) - the batch's first stage
- [Scheduled CI passes on main](/quest/m0/nightly/README.md) - the runs whose verdicts block releases
