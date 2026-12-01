# [M] Nightly batches scoped to what changed

## Goal

moq adopts the batch step [kixel-ai/quest's nightly-batch](https://github.com/kixel-ai/quest/pull/1154) ships (`quest/m0/ci/nightly-batch.md` there). Batches are signal and alerts only: they find breakage after it lands, and no release reads them, since every release runs [moq's release checks](/quest/m0/release-checks.md) on its own candidate.

- **Batch:** `nightly.yml` is moq's one nightly entry workflow, on a 6-hour schedule, calling the other scheduled suites as reusable workflows, which drop their own `schedule` triggers. Its batch step cancels the run when the newest scheduled run that tested anything already tested `main`'s current commit and no weekly suite is due. Otherwise the run tests the commits since then and writes that range (`base..head` and its PR numbers) to the job summary.
- **Scoped suites:** each suite declares its inputs and a tier. A `batch` suite runs only when its inputs changed since the commit it last tested. A `weekly` suite runs once a week whether or not `main` moved, with a full, uncached pass.
- **Alerts per suite:** a failing suite opens or updates its own incident, and only a later passing run of that suite resolves it, so a batch that skipped a red suite never clears its alert.

## Plan

Decided 2026-11-30 (maintainer, cross-repo CI plan, [kixel-ai/quest#1150](https://github.com/kixel-ai/quest/pull/1150)):

- ✅ Ship the interim now and move every repository to the 6-hour cadence at once, moq included while its nightly is red (rejected: moving each repository once its nightly is green; waiting for Kixel Quest's own coalescing).
- ✅ One entry workflow per repository, calling the other suites, so one batch step decides for every suite.

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)), superseding the 2026-11-30 choice that releases publish only a nightly-green `main` commit:

- ✅ Batches are signal and alerts only. The nightly-green check is gone, and so is every plan here to publish only nightly-green commits, cut the newest green commit, or carry a verdict forward (rejected: a nightly-green check, which scoped batches would have to carry across commits and which a release-plz bump commit or a backport never gets).
- ✅ Scope each batch to what changed (rejected: every suite in every batch, which multiplies scheduled load 4 to 10 times; a longer interval).
- ✅ Weekly suites stay weekly and are signal only, and Interop is never a release gate.

moq's tiers, from Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) and the 11-30 scheduled runs (minutes are one job's, or the longest job's):

- `batch`, also run by [the release checks](/quest/m0/release-checks.md): Gate, Features, the `Tests` lanes that check correctness, Platform (macOS, Windows), the release dry runs (Release FFI, Py FFI, Dart, JS, Swift, C, C++, libmoq, moq-relay, moq-cli, moq-gst, Docker), TS, Video, Android, X11, api-diff, and OBS. [Making the release checks fast](/quest/m0/release-checks-fast.md) shards and caches these toward 20 minutes.
- `batch`, signal only: Interop (68 min), quic-interop (53 to 65), ietf-conformance (30), and Smoke (27), whose registry and upstream channels test published packages and other implementations, not a candidate. Cache ([Cache warms once per batch](/quest/m3/ci/cache-per-batch.md)), with Smoke's nix channel taking the commit that batch's Cache published. runner-vm (a NixOS VM test under qemu), scoped to `nix/runner/`.
- `weekly`, signal only: TLA+ (72 and 46), miri (55, 31), fuzz (22 to 29 a target), Instructions (189), the Rust, browser, binding, relay-session, and io_uring benches (20 to 49), Audio quality (61), Rust coverage (27), and the mesh replays (19 to 22). The dependency audits (Rust, JS, Go, Python) are time-based, so they also run weekly. A red weekly suite also runs in the next batch that changes its inputs, so a fix clears its alert without waiting a week. Mutants already left Nightly in [moq-dev/moq#9913](https://github.com/moq-dev/moq/pull/9913).
- The weekly GStreamer CI image and Smoke toolchain update are updaters that open PRs, not suites. They keep their own weekly schedules.

Guidance for moq:

- `nightly.yml` already takes `schedule` and `workflow_call`. Change its cron to every 6 hours and its concurrency to one group with `cancel-in-progress: false`, so a run longer than 6 hours coalesces. Interop, Video, and TS already take `workflow_call`; Smoke, Instructions (`codspeed.yml`), and Cache need it. Only the batch job gets `actions: write`.
- Each suite's inputs use Quest's path-pattern rules and always include its own workflow files and `nightly.yml`. `release-gate.yml`'s per-workflow path filters are a starting list.
- Paired benches move to the weekly tier, so `sh/gh/previous-nightly.sh` picks as its base the newest run that actually ran the paired benchmark group: skip self-cancelled skips, batches that ran no bench suite, and runs that failed before the benches started. Check that the first weekly run pairs against the last pre-batch Nightly.
- Nightly and Instructions each upload an artifact named `kixel-metrics`, and in one run the later replaces the earlier. Give each a distinct `kixel-metrics-<suffix>` name, which Kixel Quest reads as separate reports.
- Alerts: `alert.yml` posts per workflow run (`workflow_run` on each watched workflow's `name:`), so a batch's failures arrive as one Nightly run. Key them per called suite instead, from the run's jobs, whose names carry the called workflow's prefix, and resolve a suite's alert only when a later run of that suite passes; a skipped suite neither passes nor fails. Follow Quest's per-suite alerts as kixel-ai/quest's ci-runs alerts quest defines them rather than building a second scheme. `just gh check`'s alert coverage check moves with it.

Tests: on the real surface, a second scheduled run with `main` unchanged cancels itself, a batch whose range touches only one suite's inputs runs only that suite, the job summary names the range, and a red suite keeps its alert through a batch that skipped it.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: quest/m0/ci/nightly-batch.md lands; check it is deleted on main

## Related

- [Every release candidate runs moq's release checks](/quest/m0/release-checks.md) - what gates releases instead
- [Cache warms once per batch](/quest/m3/ci/cache-per-batch.md) - a batch-tier suite
- [Scheduled CI passes on main](/quest/m0/nightly/README.md) - the signal these batches produce
