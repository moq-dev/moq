# [L] Nightly batches scoped to what changed

## Goal

moq adopts the batch step [kixel-ai/quest's nightly batch](https://github.com/kixel-ai/quest/blob/7f7bdef44108ff79d1d4b9e10804eb83a43ed44c/quest/m0/ci/nightly-batch.md) ships. Batches are signal and alerts only: they find breakage after it lands, and no release reads them, since every release runs [moq's release checks](/quest/0.24/release-checks.md) on its own candidate.

- **Batch:** `nightly.yml` is moq's one nightly entry workflow, on a daily schedule. Its batch step selects the suites to run, and cancels the run only when it selects none, so a skip never ends as a success. Each selected suite tests its own range, the commits since its newest tested run, which the job summary and the suite's alert name.
- **Suites:** every job `nightly.yml` runs today belongs to a reusable workflow it calls, each with declared inputs and a tier: `batch` or `weekly`. A `batch` suite runs when its inputs changed since its newest tested run. A `weekly` suite runs once a week whether or not `main` moved, with a full, uncached pass.
- **Alerts per suite:** a failing suite opens or updates its own incident, and only a later run that ran that suite and passed resolves it.

## Plan

Decided 2026-11-30 (maintainer, cross-repo CI plan, [kixel-ai/quest#1150](https://github.com/kixel-ai/quest/pull/1150)):

- ✅ Move every repository to batches at once, moq included while its nightly is red (rejected: moving each repository once its nightly is green; waiting for Kixel Quest's own coalescing). Amended 2026-12-23 (maintainer): ✅ batches run at most once a day (rejected: every 6 hours).
- ✅ One entry workflow per repository, calling the other suites, so one batch step decides for every suite.

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)), superseding the 2026-11-30 choice that releases publish only a nightly-green `main` commit:

- ✅ Batches are signal and alerts only. The nightly-green check is gone, and so is every plan to publish only nightly-green commits, cut the newest green commit, or carry a verdict forward (rejected: a nightly-green check, which scoped batches would have to carry across commits and which a release-plz bump commit or a backport never gets).
- ✅ Scope each batch to what changed (rejected: every suite in every batch, which multiplies scheduled load).
- ✅ Weekly suites stay weekly and are signal only, and Interop is never a release gate.

Decided 2026-12-01 (maintainer, [comment](https://github.com/moq-dev/moq/pull/10094#issuecomment-7329210515), recorded in [moq-dev/moq#10141](https://github.com/moq-dev/moq/pull/10141)): ✅ Instructions is a `batch`-tier suite that counts its range and bisects a rise over 1% to its landing (rejected: the `weekly` tier this plan first gave it). Amended 2026-12-26 (maintainer): ✅ drop the separate `batch-count` and `release-count` quests (`quest/0.24/batch-count.md`, `quest/0.24/release-count.md`) after [kixel-ai/quest#2491](https://github.com/kixel-ai/quest/pull/2491) retired `quest/m1/red-suites.md` and closed [kixel-ai/quest#1489](https://github.com/kixel-ai/quest/issues/1489) `NOT_PLANNED` (rejected: keeping or rewriting `batch-count.md` without the retired repeat-run red-suites filer); `instructions.yml` stays an ordinary `batch`-tier suite without the custom checkpoint/bisect runner.

Agent: m3, in the ci epic, since batches are signal and block no release.

### Tiers

Amended 2026-12-24 (maintainer, `/quest-plan` CI trim):

- ✅ Move all 12 release dry-runs + `sizes.yml` from daily `batch` to `weekly` (verified on every release candidate via the dedicated strictly-green `weekly-release.yml` caller in `RELEASE.md` until [release-checks](/quest/0.24/release-checks.md) lands; rejected: keeping Linux dry-runs daily or all 12 daily).
- ✅ Move `cache.yml` from `push: [main]` to a daily `06:00 UTC` schedule + `workflow_dispatch` (superseding the 2026-12-07 `push: [main]` trigger in [moq-dev/moq#11296](https://github.com/moq-dev/moq/pull/11296) and [moq-dev/moq#13451](https://github.com/moq-dev/moq/pull/13451)).
- ✅ Move heavy daily suites (`quic-interop` 4 external peers, `suite-tests` `fault-schedules`/`tsan`/`sweep`/`soak`/full-seed sweeps, unscoped `Gate`, `api-diff`, `features` full-workspace test, `kani`, `oss-scanner`, `ts.yml` cron, `smoke.yml` registry/upstream including weekly `moxygen`, and full 3-draft `interop-ietf`) to `weekly` while keeping fast smoke/1-pair IETF daily, and delete pure duplicates (`kuic`-vs-`kuic` QIR, `smoke.yml` 4x client matrix, standalone `c.yml`/`cpp.yml`, `features` double-compile, `drill-sensitivity`, and `instructions.sh`-covered Rust bench targets while running remaining weekly benches unpaired).

Decided 2027-01-01 (maintainer, [CI tiers](https://github.com/moq-dev/moq/pull/15222)): ✅ Keep full Biome, fallow (`js dead-code`) and `rs minimal --all` (Features `isolated`, without the workspace-hack) in the daily batch. Keep every Kani suite and every generated Rust Miri harness in Weekly. The current `release` queue still runs them all through `just gate` until [release checks](/quest/0.24/release-checks.md) lands.

Decided 2027-01-02 (maintainer, `/quest-plan` for [kixel-ai/quest#3220](https://github.com/kixel-ai/quest/pull/3220) 10-minute merge ceiling & worth-it compute): ✅ Run `rattle-rust --release` + `live_cases` bench, `just rs send-depth`, full `just rs play`, and additive-phase `api-diff.yml` in the daily `batch` tier (and `release-gate`) as they move off `main`'s merge queue ([ci-10m-main-queue-tiering.md](/quest/0.22.0/ci-10m-main-queue-tiering.md)); retire daily `fuzz-smoke` (keeping Weekly fuzzing), move cold cross-arch `rattle-arm64`/`rattle-x64` full re-proves off unconditional daily runs when unchanged, and make `cache.yml` input-scoped/weekly without double-compiling ([ci-cut-nightly-action-smoke-and-cache-waste.md](/quest/0.22.0/ci-cut-nightly-action-smoke-and-cache-waste.md)).

`batch` (daily, scoped to what changed):

- Fast release-check & signal members: `platform` (macOS/Windows), `x11`, `android` cross-build + emulator, `native` (`check-bbb`, `libmoq` C fixtures), `route-proof`, `kio-verify`, `media-firefox`, `priming-macos`, `video`, `runner-vm`, `ietf-conformance`, `features` (`isolated`/`media`/`crates`/`doc`), grouped fast `suite-tests` lanes (including full Biome and fallow, `c/cpp sanitize` with clang and 1/10th-seed `quic-sim`/`route-sweep`/`route-race`), `interop` (`moq-lite` matrix + 1-pair latest-draft IETF + `wire-compat`), and `instructions`.

`weekly`, release-check members (still block release cuts; red runs file in `0`):

- All 12 release dry-runs, unscoped `Gate`, full `api-diff`, full-workspace `--all-features` tests, `ts.yml`, and weekly `suite-tests` release-check members (`rs tsan {core,relay,media}`, `rs sweep`, full-seed `quic-sim`/`route-sweep`/`route-race`).

`weekly`, signal only (red runs file in `0.22.0`):

- `sizes.yml`, `quic-interop` (4 external peers, no self-pair), `kani`, `oss-scanner`, full 3-draft `interop-ietf`, deduplicated `smoke.yml` (including `moxygen`, also triggered after release publishes), `fault-schedules`, `test soak`, `test route-bench`, `test steady` (`lite-07`, 900 s / 300 s warm-up), `miri`, `miri-seeds`, and `rattle-rust miri`.
- [Warm-pull TLA+](/rs/kixel-net/verify/warm/README.md) until [the relay port](/quest/0.24/cache-routing/select.md) replaces it with `klaw`, `fuzz` (up to 29 a target), `audio-quality`, `video-quality`, mesh replays, Rust & JS coverage, time-based dependency audits, and unpaired weekly benchmarks (excluding targets counted by `sh/rs/instructions.sh`) + `benchmark-site` (`drill-sensitivity` and `cargo-mutants` are retired).

The weekly GStreamer CI image and Smoke toolchain update are updaters that open PRs, not suites. They keep their own weekly schedules. `cache.yml` runs on a daily `06:00 UTC` schedule + `workflow_dispatch`.

### Guidance

- Adopt the step as kixel-ai/quest ships it. Where it differs from this guidance (it caches task results through `quest run`, where this plan selects per suite from each suite's own run history), follow it and record why here. Its `main -> stable` promotion PR refresh applies only once moq adopts kixel-ai/quest's main/stable contract; until then cuts follow [RELEASE.md](/RELEASE.md).
- Interim split (decided 2026-12-12, [workflow split](https://github.com/moq-dev/moq/pull/11622), extended by the CI trim): while this quest waits on `kixel-ai/quest`'s shared batch step, `nightly.yml` temporarily splits out thin `nightly-signal.yml` (daily signal `batch`-tier suites), `weekly-release.yml` (strictly-green weekly release-check members dispatched on release cuts), and `weekly.yml` (signal-only `weekly`-tier suites) callers over reusable suites so release-gating Nightly and Weekly release stay strictly green; when this quest lands, it reunifies those reusable suites under the single daily `nightly.yml` entry workflow and retires the temporary callers, including the chained `sizes.yml`.
- `nightly.yml` declares only `workflow_dispatch` and `schedule` today. Its inline jobs move into reusable workflows (or `quest.toml` tasks once Quest's fleet CI scheduler adopts them): the `Nightly` matrix, `tests`, `gate`, `fuzz`, `route-proof`, `kio-verify`, `media-firefox`, `audio-quality`, `sizes`, and `benchmark-site`. Keep the daily cron and change the concurrency to one group with `cancel-in-progress: false`. Interop, Video, and TS already take `workflow_call`; Smoke and Instructions (`instructions.yml`) need it (`cache.yml` runs on its own daily `06:00 UTC` schedule + `workflow_dispatch`). Only the batch job gets `actions: write`.
- A suite's newest tested run is the newest counted run in which its jobs ran and concluded `success` or `failure`. A run that skipped it or was cancelled leaves it untested, so a suite that failed to start is still selected next tick. Re-running a failed attempt on the same commit clears an infrastructure failure, such as B2's `503 SlowDown`, without waiting for its inputs to change.
- Each suite's inputs use Quest's path-pattern rules and always include its own workflow files and `nightly.yml`. `release-gate.yml`'s per-workflow path filters are a starting list; [release checks](/quest/0.24/release-checks.md) deletes that file first, so read them from its last commit in git history. The `c sanitize` and `cpp sanitize` lanes (`Tests` in `nightly.yml`, release-check members) read C's or C++'s inputs, which include `rs/moq-ffi`'s closure, plus `sh/sanitize.sh`. TS's inputs are the activated closure of `test/ts/run.sh`'s packages, and the drift check `sh/gh/ts-paths.py` ran against `release-gate.yml` (also deleted there) comes back from git history, with its test `sh/gh/ts-paths.test.py`, to guard them.
- Kept weekly benchmarks run unpaired (head-only trend recording); only a dispatch's explicit `bench-base` pairs them.
- Jobs post their results with `just gh ci-post`. In one run a later post replaces an earlier one of the same job name, so give each posting job its own.
- Alerts: `alert.yml` posts per workflow run (`workflow_run` on each watched workflow's `name:`), so a batch's failures arrive as one Nightly run. Key them per called suite instead (replacing `nightly.yml`'s `gate-issue` job, which does this for Gate alone), from the run's jobs, whose names carry the called workflow's prefix, and resolve a suite's alert only when a later run of that suite passes; a skipped suite neither passes nor fails. `just gh check`'s alert coverage check moves with it. `alert.yml` also alerts on a cancelled scheduled Nightly, so exempt the runs the batch step cancels itself. `kixel-ai/quest#1989` shipped main-branch red-suite filing while `kixel-ai/quest#2491` retired the follow-up `quest/m1/red-suites.md` (`stable`/repeat-run) plan; every release-check member (whether on the `batch` tier or the `weekly` release-check tier: the 12 release dry-runs, Gate, full `api-diff`, full-workspace `--all-features`, TS, `tsan`, `sweep`, and full-seed `quic-sim`/`route-sweep`/`route-race`) belongs in `0` ([questline](/quest/README.md)), while a red signal-only suite (Interop, quic-interop, ietf-conformance, Smoke, Cache, sizes, the OSS scanner, the emulated legs, and the signal-only weekly suites) files in the active fixes and velocity milestone (`0.22.0`), into the open `test-flakes-N` epic for flakes or directly in `0.22.0` for non-flake infrastructure/CI issues (a Cache `503 SlowDown` or a weekly bench regression is not a flake).

Tests: on the real surface, a second scheduled run with no suite due cancels itself, a `main` that moved only by files no suite reads cancels too, a batch whose range touches only one suite's inputs runs only that suite, each selected suite's range is in the job summary, and a red suite keeps its alert through a batch that skipped it.

Public API: none. Wire: none.

## Related

- [Every release candidate runs moq's release checks](/quest/0.24/release-checks.md) - what gates releases instead, and the members the `batch` tier runs
