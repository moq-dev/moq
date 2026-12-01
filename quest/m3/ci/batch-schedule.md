# [S] Heavy suites run in 6-hour batches when main changed

## Goal

moq's heavy scheduled suites (Nightly, Interop, Video, TS, and Instructions) run on `main` in one batch every 6 hours, and only when `main` has changed since the last batch. Cache warms first in each batch, and the batch's Smoke runs against what that Cache published. A workflow whose inputs change without a push to `main` keeps a clock of its own, so it still catches what it exists to catch.

## Plan

Decided 2026-11-30 (maintainer, cross-repo CI planning): heavy suites run on `main` every 6 hours whenever `main` changed (coalesced batches), and a red scheduled job blocks releases until it is fixed or deliberately removed. Today every suite runs on its own daily cron (`nightly.yml` and `codspeed.yml` at 07:00 UTC, `interop.yml`, `video.yml`, `ts.yml`, and `smoke.yml` at 08:00), whether or not `main` changed, and nothing orders Cache before Smoke.

Agent recommendation (2026-11-30, for review in the planning PR): one coordinator workflow, `batch.yml`, on a 6-hour `schedule` plus `workflow_dispatch`. Its first job compares `main`'s head with the head of the last batch run that completed and ends there when they match. Otherwise it calls Cache, then the heavy suites, as reusable workflows (`workflow_call`, which Nightly already takes). The suites drop their own `schedule` triggers. Then the batch's runs share one commit, and a red run names the batch that broke it. Keep each suite's `workflow_dispatch` for manual runs.

What moves with the suites (found by review, 2026-11-30):

- Kixel Quest's release check reads the latest completed scheduled run of each workflow, so an idle tick that ends green would clear a red batch's release hold while `main` still carries the break. An idle tick reports the last batch that ran the suites: it fails when that batch failed.
- Nightly and Instructions each upload an artifact named `kixel-metrics`. As jobs of one coordinator run, the later upload replaces the earlier. Give each a distinct `kixel-metrics-<suffix>` name, which Kixel Quest reads as separate reports.
- `sh/gh/previous-nightly.sh` picks the paired benchmark base from scheduled runs of `nightly.yml`. Point it at the previous batch that ran Nightly's paired benchmarks, skipping idle ticks, and check the first batch pairs against the last standalone Nightly.
- The batch passes the commit its Cache run published straight to its Smoke, rather than Smoke looking it up (see [Cache warms once per batch](/quest/m3/ci/cache-per-batch.md)).

Some scheduled checks find breaks that never touch `main`, so a change-gated batch would miss them (found by review, 2026-11-30):

- Smoke's registry channels (Homebrew, the `:latest` Docker images, the published packages) test releases, which a `release`-line backport can publish with no push to `main`.
- Nightly's Rust, JS, Go, and Python audits fail on newly published advisories, whatever the tree.
- The weekly GStreamer CI image and Smoke toolchain update jobs track upstream releases.

Public API: none. Wire: none.

## Waiting

- Maintainer: the 6-hour batch runs only when `main` changed, but Smoke's registry channels, Nightly's dependency audits, and the weekly GStreamer CI image and Smoke toolchain jobs find breaks that arrive without a push to `main` (a `release` backport publishing a package, a new advisory). Which of them keep a clock?
  - Keep those on a daily clock beside the batch (Recommended) - Smoke and the audits run daily whether or not `main` changed, also in the batch when it did, and the two weekly jobs stay weekly. A broken release or a new advisory still turns a scheduled run red within a day.
  - Everything in the batch - simpler, but a backport that breaks a published package, or an advisory, stays unseen until the next push to `main`.

## Related

- [Cache warms once per batch](/quest/m3/ci/cache-per-batch.md) - the batch's first stage
- [Scheduled CI passes on main](/quest/m0/nightly/README.md) - the runs whose verdicts block releases
