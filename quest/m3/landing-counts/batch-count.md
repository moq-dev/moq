# [M] Nightly batches count each range and bisect a regression to its landing

## Goal

The Instructions workflow (`.github/workflows/instructions.yml`) becomes a `batch`-tier suite of the 6-hour Nightly batches. On each run it counts its range: the commits since its checkpoint, which the batch step hands it. It counts the range's base and head under `swole sim`, on the counted targets whose packages the range changed.

For each row that rose more than 1% (or a sampled row that rose beyond its spread), it runs `git bisect run` across the batch range over `swole sim --benchmarks <regressed> --allow-missing --report <report.json>` (exiting 125 on unmeasurable steps) to find the first bad commit and the PR that landed it. The suite then fails, with each culprit PR, its moved rows, and swole's table and moved functions in the job summary and an artifact.

A range that changes no counted package skips the count and passes. The `benchmarks` dispatch input, and every place that describes Kixel Quest bisecting through it, are deleted:

- `bench/README.md`'s "Instruction counts" and "Kixel Quest" sections;
- `sh/rs/instructions.sh`'s `--benchmarks` comment about bisect steps;
- the "Instructions" entries in `.github/workflows/alert.yml` and [retire-alert-workflow](/quest/parked/retire-alert-workflow.md), once per-suite alerts replace them.

## Plan

Settled in the [epic](/quest/m3/landing-counts/README.md): batch tier, the 1% bound, and bisecting to the landing.

Guidance, for the implementer to confirm against the tree:

- **Selection.** Count the targets in `sh/rs/instructions.sh`'s list whose package changed in the range, or depends on a package that did, using `cargo metadata` at the head and `sh/changed.sh` for the diff.
  - A `Cargo.lock` change selects the dependents of the packages whose versions moved.
  - A bench that reads another crate's source through `#[path]`, as `rs/moq-net/benches/schedule.rs` reads kuic's scheduler, has no Cargo edge to it, so reuse `sh/rs/select.sh`'s cross-crate source-read selection rather than `cargo metadata` alone.
  - A change to the toolchain, `flake.lock`, the swole pin, `sh/rs/instructions.sh`, the root `Cargo.toml` (its profiles, which benches inherit, and its workspace lints and dependencies), or `.cargo/config.toml` selects everything, as does a range whose two ends have different fingerprints. A full count of the Criterion benches took 189 minutes on the hosted runner at `--jobs 1`; swole's harness counts each single-threaded bench once. Run it at the runner's core count once [repeatable-instruction-counts](/quest/0.22.0/repeatable-instruction-counts.md) makes counts load-independent, and record its time here.
- **Selection format.** `--benchmarks` takes full benchmark names (`rs/<pkg>/benches/<target>.rs::...`), not target names, and fails when none match. So either add a target selector to `sh/rs/instructions.sh` or expand targets to names. An empty selection skips the call.
- **Counting and bisecting.** `just rs instructions compare <base>` counts both ends from one worktree under `~/.cache/swole`, so paths and fingerprints match. To name the first bad commit across `<base>..<head>`, run `git bisect run` from a clean working tree following swole's recipe (`kixel-ai/swole` `docs/agent-workflow.md`): each step deletes any prior `report.json`, runs `swole sim --benchmarks <regressed> --allow-missing --report report.json` (through `just rs instructions run`), and reads the measure that crossed the bound (`benchmarks.<name>.head.instructions`, or `benchmarks.<name>.head["estimated cycles"]` when only estimated cycles moved). The step exits `125` when the run fails, that key is missing, or the counts fall on both sides of the midpoint cutoff; otherwise `0` when all counts are on the good side and `1` when all are on the bad side (for sampled counts, judge by `lower`/`upper`, never `value` alone). Because a midpoint cutoff can still name a landing that rose less than 1% on its own (100,000 to 100,950 to 101,100 names the first), count the named commit against its parent and name its PR (from the squash commit's subject) only if it crosses the same threshold on its own (1% for an exact row, its spread for a sampled one); otherwise report the regression and its range, naming the commits counted rather than picking one.
- **Pin.** Base-result reuse and the moved-function table need a swole newer than moq's pin, which was 266 commits behind swole's `main` on 2026-12-01. Bump it here; swole's harness and runner versions must match ([kixel-ai/swole#67](https://github.com/kixel-ai/swole/pull/67)), so bump `Cargo.lock`'s swole too if [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) has landed.
- **kuic landings already judged.** [kuic's landing count](/quest/m3/kuic-perf/landing.md) counts each landing that can move kuic against its parent. Skip kuic's rows for every landing in the range it passed, filed, or a maintainer accepted, so a kuic regression is one `0` quest, and one accepted by deleting its quest is never filed again. Count kuic for a landing it missed or failed to count.
- **Artifact name.** Upload as its own `kixel-metrics-<suffix>`, as [nightly-batch](/quest/0.22.0/ci/nightly-batch.md) asks, so it never overwrites Nightly's. Keep this upload when [quest-ci-post](/quest/0.22.0/ci/quest-ci-post.md) drops the other `kixel-metrics*` uploads: the red-suites filer is to read its culprit PR and moved rows (the epic's Waiting).
- **Verification.** On the real surface, check four cases: a batch whose range touches no counted package skips the count; a range with a scratch regression names its PR; a red run's range counts as tested only once its `0` quest is on `main`, so the next batch then counts only what landed after it (decided 2026-12-02 with [release-count](/quest/m3/landing-counts/release-count.md)). Its `0` quest is on `main` once `main`'s `quest/0/` history holds the filer's quest for this suite naming that run's ID (`git log -S <run-id> origin/main -- quest/0/`, keeping only the filer's commits to an Instructions quest, whether it opened that quest or added the run to the suite's open incident), which still finds it after a maintainer accepts the regression by deleting it. Nightly's suites share one workflow run ID, so a quest another suite's failure filed for the same run never settles it (decided 2026-12-06 on [moq-dev/moq#10272](https://github.com/moq-dev/moq/pull/10272)). The checkpoint is the newest tested run with no unfiled red Instructions run at or before it, so a later green batch, whose range an improvement can offset, never moves it past a red run still waiting on its quest, the fourth case (decided 2026-12-06 on [moq-dev/moq#10272](https://github.com/moq-dev/moq/pull/10272)). A release check's run on a named `main` commit is an ordinary batch and moves the checkpoint the same way.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: the [red suites](https://github.com/kixel-ai/quest/blob/8ecc1f2b54df223f5f6583c25ddc630e9b741017/quest/m0/ci/red-suites.md) filer records the run ID of every red Instructions run in `main`'s `quest/0/`, including a repeat red run recounting a range whose earlier red run is still open, by adding its ID to the suite's open incident (the [epic](/quest/m3/landing-counts/README.md)'s Waiting ask). Until then a repeat red run is never named on `main`, so it holds the checkpoint, and with it every backport, indefinitely. Build the checkpoint only once this ships; check that kixel-ai/quest's filer plan or code adds each repeat run's ID to the open incident.

## Required

- [Nightly batches](/quest/0.22.0/ci/nightly-batch.md) - batches Nightly and hands each suite its range
- [Every counted bench repeats its instruction count](/quest/0.22.0/repeatable-instruction-counts.md) - a count that moves between runs of the same code would file false regressions
