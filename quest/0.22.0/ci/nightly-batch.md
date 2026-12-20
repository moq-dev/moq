# [L] Nightly batches scoped to what changed

## Goal

moq adopts the batch step [kixel-ai/quest's nightly batch](https://github.com/kixel-ai/quest/blob/7f7bdef44108ff79d1d4b9e10804eb83a43ed44c/quest/m0/ci/nightly-batch.md) ships. Batches are signal and alerts only: they find breakage after it lands, and no release reads them, since every release runs [moq's release checks](/quest/0.22.0/ci/release-checks.md) on its own candidate.

- **Batch:** `nightly.yml` is moq's one nightly entry workflow, on a 6-hour schedule. Its batch step selects the suites to run, and cancels the run only when it selects none, so a skip never ends as a success. Each selected suite tests its own range, the commits since its newest tested run, which the job summary and the suite's alert name.
- **Suites:** every job `nightly.yml` runs today belongs to a reusable workflow it calls, each with declared inputs and a tier: `batch` or `weekly`. A `batch` suite runs when its inputs changed since its newest tested run. A `weekly` suite runs once a week whether or not `main` moved, with a full, uncached pass.
- **Alerts per suite:** a failing suite opens or updates its own incident, and only a later run that ran that suite and passed resolves it.

## Plan

Decided 2026-11-30 (maintainer, cross-repo CI plan, [kixel-ai/quest#1150](https://github.com/kixel-ai/quest/pull/1150)):

- ✅ Move every repository to the 6-hour cadence at once, moq included while its nightly is red (rejected: moving each repository once its nightly is green; waiting for Kixel Quest's own coalescing).
- ✅ One entry workflow per repository, calling the other suites, so one batch step decides for every suite.

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)), superseding the 2026-11-30 choice that releases publish only a nightly-green `main` commit:

- ✅ Batches are signal and alerts only. The nightly-green check is gone, and so is every plan to publish only nightly-green commits, cut the newest green commit, or carry a verdict forward (rejected: a nightly-green check, which scoped batches would have to carry across commits and which a release-plz bump commit or a backport never gets).
- ✅ Scope each batch to what changed (rejected: every suite in every batch, which multiplies scheduled load 4 to 10 times; a longer interval).
- ✅ Weekly suites stay weekly and are signal only, and Interop is never a release gate.

Decided 2026-12-01 (maintainer, [comment](https://github.com/moq-dev/moq/pull/10094#issuecomment-7329210515), recorded in [moq-dev/moq#10141](https://github.com/moq-dev/moq/pull/10141)): ✅ Instructions is a `batch`-tier suite that counts its range and bisects a rise over 1% to its landing (rejected: the `weekly` tier this plan first gave it). [The batch count](/quest/0.22.0/landing-counts/batch-count.md) builds it.

Agent: m3, in the ci epic, since batches are signal and block no release.

### Tiers

`batch`:

- Every member of [moq's release checks](/quest/0.22.0/ci/release-checks.md), which lists them.
- Signal only: Interop (68), quic-interop (53 to 65), and ietf-conformance (30), never a release gate.
- Signal only: Smoke's nix and local lanes (27). Its registry and upstream-Docker lanes test what is published, so they also run after every release publish and weekly, not only when `main` changes. Its Cloudflare interoperability job builds Cloudflare's client from Git HEAD, which changes without `main` moving, so it runs weekly too.
- Signal only: the Android emulator (3), and runner-vm (4), scoped to `nix/runner/`. (`cache.yml` stays on `push: [main]` with path-filtered `warm` debouncing per [moq-dev/moq#11296](https://github.com/moq-dev/moq/pull/11296), decided 2026-12-07, so Smoke's `cache-rev` keeps fresh pins.)
- Signal only: Shipping sizes (14), a day-over-day report. Its collector reads every artifact family from the same run and refuses a missing one, so a batch that selects it also selects every release dry run it measures.
- Signal only: the OSS scanner build (10), in a batch when its inputs change and weekly too, since a rule change upstream or a new native dependency breaks it without a local diff (`oss-scanner.yml`'s header).

`weekly`, signal only:

- TLA+ (72, 46), miri (55) and miri-seeds (31), fuzz (up to 29 a target), Audio quality (61), the mesh replays (22, 19), Rust coverage (27) and JS coverage (2), and the Rust, JS, Go, and Python audits, which are time-based.
- Every paired bench and the Benchmark site: Rust supplemental and standalone (49 together before their split), shared (47), targets (44), application tests (38), benchmark tests (25), relay session (21), io_uring (20), browser smoke (42), binding runners (42), and JS (13).
- `Tests (test route-bench)` (35), `Tests (test steady)` (34 over one version; about 65 now that it soaks lite-07 and lite-06, a heap-growth soak of one broadcast), and `Tests (test drill-sensitivity)` (19, a mutation sweep).
- Mutants already left Nightly in [moq-dev/moq#9913](https://github.com/moq-dev/moq/pull/9913).

The weekly GStreamer CI image and Smoke toolchain update are updaters that open PRs, not suites. They keep their own weekly schedules.

### Guidance

- Adopt the step as kixel-ai/quest ships it. Where it differs from this guidance (it caches task results through `quest run`, where this plan selects per suite from each suite's own run history), follow it and record why here. Its `main -> stable` promotion PR refresh applies only once moq adopts kixel-ai/quest's main/stable contract; until then cuts follow [RELEASE.md](/RELEASE.md).
- Interim split (decided 2026-12-12, [workflow split](https://github.com/moq-dev/moq/pull/11622)): while this quest waits on `kixel-ai/quest`'s shared batch step, `nightly.yml` temporarily splits out thin `nightly-signal.yml` (daily signal `batch`-tier suites) and `weekly.yml` (`weekly`-tier suites) callers over reusable suites so release-gating Nightly stays strictly green; when this quest lands, it reunifies those reusable suites under the single 6-hour `nightly.yml` entry workflow and retires the temporary callers, including the chained `sizes.yml`.
- `nightly.yml` declares only `workflow_dispatch` and `schedule` today. Its inline jobs move into reusable workflows, unless [release checks](/quest/0.22.0/ci/release-checks.md) already moved them: the `Nightly` matrix, `tests`, `gate`, `fuzz`, `tla`, `route-proof`, `kio-verify`, `media-firefox`, `audio-quality`, `sizes`, and `benchmark-site`. Change the cron to every 6 hours and the concurrency to one group with `cancel-in-progress: false`. Interop, Video, and TS already take `workflow_call`; Smoke and Instructions (`instructions.yml`) need it (`cache.yml` stays on `push: [main]` per [moq-dev/moq#11296](https://github.com/moq-dev/moq/pull/11296)). Only the batch job gets `actions: write`.
- A suite's newest tested run is the newest counted run in which its jobs ran and concluded `success` or `failure`. A run that skipped it or was cancelled leaves it untested, so a suite that failed to start is still selected next tick. Instructions is stricter: its range starts at the [batch count](/quest/0.22.0/landing-counts/batch-count.md)'s checkpoint, the newest tested run with no unfiled red Instructions run at or before it, where a red run is filed once `main`'s `quest/0/` history holds the filer's Instructions quest naming its run ID. A [release check](/quest/0.22.0/landing-counts/release-count.md) also runs it as an ordinary batch on a named `main` commit, which the shared step must support first ([kixel-ai/quest#1489](https://github.com/kixel-ai/quest/issues/1489)). Re-running a failed attempt on the same commit clears an infrastructure failure, such as B2's `503 SlowDown`, without waiting for its inputs to change.
- Each suite's inputs use Quest's path-pattern rules and always include its own workflow files and `nightly.yml`. `release-gate.yml`'s per-workflow path filters are a starting list; [release checks](/quest/0.22.0/ci/release-checks.md) deletes that file first, so read them from its last commit in git history. The `c sanitize` and `cpp sanitize` lanes (`Tests` in `nightly.yml`, release-check members) read C's or C++'s inputs, which include `rs/moq-ffi`'s closure, plus `sh/sanitize.sh`. TS's inputs are the activated closure of `test/ts/run.sh`'s packages, and the drift check `sh/gh/ts-paths.py` ran against `release-gate.yml` (also deleted there) comes back from git history, with its test `sh/gh/ts-paths.test.py`, to guard them.
- Paired benches move to the weekly tier, so `sh/gh/previous-nightly.sh` picks as its base the newest run that actually ran the paired benchmark group: skip self-cancelled skips, batches that ran no bench suite, and runs that failed before the benches started. Check that the first weekly run pairs against the last pre-batch Nightly.
- Nightly and Instructions each upload an artifact named `kixel-metrics`, and in one run the later replaces the earlier. Give each a distinct `kixel-metrics-<suffix>` name, which Kixel Quest reads as separate reports.
- Alerts: `alert.yml` posts per workflow run (`workflow_run` on each watched workflow's `name:`), so a batch's failures arrive as one Nightly run. Key them per called suite instead, from the run's jobs, whose names carry the called workflow's prefix, and resolve a suite's alert only when a later run of that suite passes; a skipped suite neither passes nor fails. `just gh check`'s alert coverage check moves with it. kixel-ai/quest's [red suites](https://github.com/kixel-ai/quest/blob/7f7bdef44108ff79d1d4b9e10804eb83a43ed44c/quest/m0/ci/red-suites.md) files a red `batch` suite as a `0` quest (first milestone in `comparePaths` order) from the same run history. Only release-check members belong in `0` ([questline](/quest/README.md)): a red signal-only suite (Interop, quic-interop, ietf-conformance, Smoke, Cache, sizes, the OSS scanner, the emulated legs, the weekly tier) files in the active fixes and velocity milestone (`0.22.0`, with non-Interop flakes joining `0.22.x/test-flakes-6` until `#11238` merges and it moves), to [interop green](/quest/0.22.0/interop-green/README.md), the open test-flakes epic, or the ci epic, as the questline routes it (a Cache `503 SlowDown` or a weekly bench regression is not a flake). Configure that split when adopting red suites, or raise it in kixel-ai/quest if its step cannot tell members apart.

Tests: on the real surface, a second scheduled run with no suite due cancels itself, a `main` that moved only by files no suite reads cancels too, a batch whose range touches only one suite's inputs runs only that suite, each selected suite's range is in the job summary, and a red suite keeps its alert through a batch that skipped it.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: `quest/m0/ci/nightly-batch.md` lands (the shared batch step); check it is deleted on kixel-ai/quest's main

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - what gates releases instead, and the members the `batch` tier runs
- [Nightly batches count each range](/quest/0.22.0/landing-counts/batch-count.md) - the Instructions suite
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - the signal these batches produce
