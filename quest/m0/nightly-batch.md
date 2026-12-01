# [L] Nightly batches scoped to what changed

## Goal

moq adopts the batch step [kixel-ai/quest's nightly-batch](https://github.com/kixel-ai/quest/pull/1154) ships (`quest/m0/ci/nightly-batch.md` there). Batches are signal and alerts only: they find breakage after it lands, and no release reads them, since every release runs [moq's release checks](/quest/m0/release-checks.md) on its own candidate.

- **Batch:** `nightly.yml` is moq's one nightly entry workflow, on a 6-hour schedule. Its batch step selects the suites to run from each suite's own history, and cancels the run only when it selects none, so a skip never ends as a success. Each selected suite tests its own range, the commits since its newest tested run, which the job summary and the suite's alert name.
- **Suites:** every job `nightly.yml` runs today belongs to a reusable workflow it calls, each with declared inputs and a tier: `batch` or `weekly`. A `batch` suite runs when its inputs changed since its newest tested run. A `weekly` suite runs once a week whether or not `main` moved, with a full, uncached pass.
- **Alerts per suite:** a failing suite opens or updates its own incident, and only a later run that ran that suite and passed resolves it.

## Plan

Decided 2026-11-30 (maintainer, cross-repo CI plan, [kixel-ai/quest#1150](https://github.com/kixel-ai/quest/pull/1150)):

- ✅ Ship the interim now and move every repository to the 6-hour cadence at once, moq included while its nightly is red (rejected: moving each repository once its nightly is green; waiting for Kixel Quest's own coalescing).
- ✅ One entry workflow per repository, calling the other suites, so one batch step decides for every suite.

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)), superseding the 2026-11-30 choice that releases publish only a nightly-green `main` commit:

- ✅ Batches are signal and alerts only. The nightly-green check is gone, and so is every plan here to publish only nightly-green commits, cut the newest green commit, or carry a verdict forward (rejected: a nightly-green check, which scoped batches would have to carry across commits and which a release-plz bump commit or a backport never gets).
- ✅ Scope each batch to what changed (rejected: every suite in every batch, which multiplies scheduled load 4 to 10 times; a longer interval).
- ✅ Weekly suites stay weekly and are signal only, and Interop is never a release gate.

### Tiers

Minutes are from Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) and the other 11-30 scheduled runs (one job's, or the longest job's). The release checks are exactly the first list, and [release-checks-fast](/quest/m0/release-checks-fast.md) gets them toward 20 minutes.

`batch`, and a member of `release-checks.yml`:

- Gate (26), Features (60+), and every `Tests` lane except those moved to weekly below: doctest, multicast, quic-sim, quic-stress, render-sw, rung-disable, sweep, tsan, uring, v4l2, audio-devices, cli-export, hls-conformance, drain, drill impaired, json-properties, qmux, resume-model, route-race (25), route-sweep (30), `gh test-integration`, and `js worklet-matrix`.
- Platform macOS (79) and Windows (47), X11 (10), C (6), C++ (5), Android's build (4), OBS (10), OBS TSan (12), libmoq C fixtures (11), BBB rendition alignment (8), the Firefox player's media lane (11), audio-replay (1), the Agda route proof (5), and the Verus kio log proof (1).
- api-diff, run with the release kind the queue names (see [release checks](/quest/m0/release-checks.md)), TS (49), and Video (1).
- Released wire compatibility (`just test wire-compat`), moved out of `interop.yml` into a suite of its own. It checks moq's own published releases against this tree, the backward-compatibility rule `AGENTS.md` sets for wire changes, not another implementation.
- The release dry runs: Release FFI (Shared moq-ffi, Go, Kotlin, Dart, Swift, C++ native input), Release Py FFI, Release Dart, Release JS, Release Swift Lib, Release Kotlin lib, libmoq, Release C, Release Cpp, moq-relay, moq-cli, moq-gst, Docker, moq.sh, and io_uring (`uring.yml`). Release Kotlin lib, moq.sh, and io_uring run today only in `release-gate.yml`, which [release checks](/quest/m0/release-checks.md) deletes.

`batch`, signal only:

- Interop (68), quic-interop (53 to 65), and ietf-conformance (30): interop, never a release gate.
- Smoke's nix and local lanes (27). Its registry and upstream-Docker lanes test what is published, so they also run after every release publish and weekly, not only when `main` changes. Its Cloudflare interoperability job builds Cloudflare's client from Git HEAD, which changes without `main` moving, so it runs weekly too.
- Cache ([Cache warms once per batch](/quest/m3/ci/cache-per-batch.md)).
- The Android emulator (3) and runner-vm (4), the two emulated legs ([release-checks-fast](/quest/m0/release-checks-fast.md) says why), and runner-vm is scoped to `nix/runner/`.
- Shipping sizes (14), a day-over-day report. Its collector reads every artifact family from the same run and refuses a missing one, so a batch that selects it also selects every release dry run it measures.
- The OSS scanner build (10): in a batch when its inputs change, and weekly too, since a rule change upstream or a new native dependency breaks it without a local diff (`oss-scanner.yml`'s header).

`weekly`, signal only:

- TLA+ (72, 46), miri (55) and miri-seeds (31), fuzz (up to 29 a target), Audio quality (61), the mesh replays (22, 19), Rust coverage (27) and JS coverage (2), and the Rust, JS, Go, and Python audits, which are time-based.
- Every bench and the Benchmark site: Rust supplemental (49), shared (47), targets (44), application tests (38), benchmark tests (25), relay session (21), io_uring (20), browser smoke (42), binding runners (42), JS (13), and Instructions (189).
- `Tests (test route-bench)` (35), `Tests (test steady)` (34, a heap-growth soak of one broadcast), and `Tests (test drill-sensitivity)` (19, a mutation sweep).
- Mutants already left Nightly in [moq-dev/moq#9913](https://github.com/moq-dev/moq/pull/9913), so there is nothing to move.

The weekly GStreamer CI image and Smoke toolchain update are updaters that open PRs, not suites. They keep their own weekly schedules.

### Guidance

- `nightly.yml` declares only `workflow_dispatch` and `schedule` today. Its own jobs (the `Nightly` matrix, `tests`, `gate`, `fuzz`, `tla`, `route-proof`, `kio-verify`, `media-firefox`, `audio-quality`, `sizes`, `benchmark-site`) move into reusable workflows that both `nightly.yml` and `release-checks.yml` call, so a suite is one workflow wherever it runs. Change `nightly.yml`'s cron to every 6 hours and its concurrency to one group with `cancel-in-progress: false`. Interop, Video, and TS already take `workflow_call`; Smoke, Instructions (`codspeed.yml`), and Cache need it. Only the batch job gets `actions: write`.
- Select per suite, as the upstream step does: a suite's newest tested run is the newest counted run in which its jobs ran and concluded `success` or `failure`. A run that skipped it or was cancelled leaves it untested, so a suite that failed to start is still selected next tick. Re-running a failed attempt on the same commit clears an infrastructure failure, such as B2's `503 SlowDown`, without waiting for its inputs to change.
- Each suite's inputs use Quest's path-pattern rules and always include its own workflow files and `nightly.yml`. `release-gate.yml`'s per-workflow path filters are a starting list.
- Paired benches move to the weekly tier, so `sh/gh/previous-nightly.sh` picks as its base the newest run that actually ran the paired benchmark group: skip self-cancelled skips, batches that ran no bench suite, and runs that failed before the benches started. Check that the first weekly run pairs against the last pre-batch Nightly.
- Nightly and Instructions each upload an artifact named `kixel-metrics`, and in one run the later replaces the earlier. Give each a distinct `kixel-metrics-<suffix>` name, which Kixel Quest reads as separate reports.
- Alerts: `alert.yml` posts per workflow run (`workflow_run` on each watched workflow's `name:`), so a batch's failures arrive as one Nightly run. Key them per called suite instead, from the run's jobs, whose names carry the called workflow's prefix, and resolve a suite's alert only when a later run of that suite passes; a skipped suite neither passes nor fails. Follow the per-suite alerts kixel-ai/quest's ci-runs alerts quest defines rather than building a second scheme. `just gh check`'s alert coverage check moves with it.

Tests: on the real surface, a second scheduled run with no suite due cancels itself, a `main` that moved only by files no suite reads cancels too, a batch whose range touches only one suite's inputs runs only that suite, each selected suite's range is in the job summary, and a red suite keeps its alert through a batch that skipped it.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: quest/m0/ci/nightly-batch.md lands; check it is deleted on main

## Related

- [Every release candidate runs moq's release checks](/quest/m0/release-checks.md) - what gates releases instead
- [Cache warms once per batch](/quest/m3/ci/cache-per-batch.md) - a batch-tier suite
- [Scheduled CI passes on main](/quest/m0/nightly/README.md) - the signal these batches produce
