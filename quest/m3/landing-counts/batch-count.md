# [M] Nightly batches count each range and bisect a regression to its landing

## Goal

The Instructions workflow (`.github/workflows/codspeed.yml`) becomes a `batch`-tier suite of the 6-hour Nightly batches. On each run it counts its range: the commits since its newest tested run, which the batch step hands it. It counts the range's base and head under `swole sim`, on the counted targets whose packages the range changed.

For each row that rose more than 1% (or a sampled row that rose beyond its spread), it runs `swole bisect` inside the range to find the first bad commit and the PR that landed it. The suite then fails, with each culprit PR, its moved rows, and swole's table and moved functions in the job summary and an artifact.

A range that changes no counted package skips the count and passes. The `benchmarks` dispatch input, and every place that describes Kixel Quest bisecting through it, are deleted:

- `bench/README.md`'s "Instruction counts" and "Kixel Quest" sections;
- `sh/rs/instructions.sh`'s `--benchmarks` comment about bisect steps;
- the "Instructions" entries in `.github/workflows/alert.yml` and [retire-alert-workflow](/quest/m3/retire-alert-workflow.md), once per-suite alerts replace them.

## Plan

Settled in the [epic](/quest/m3/landing-counts/README.md): batch tier, the 1% bound, and bisecting to the landing.

Guidance, for the implementer to confirm against the tree:

- **Selection.** Count the targets in `sh/rs/instructions.sh`'s list whose package changed in the range, or depends on a package that did, using `cargo metadata` at the head and `sh/changed.sh` for the diff.
  - A `Cargo.lock` change selects the dependents of the packages whose versions moved.
  - A bench that reads another crate's source through `#[path]`, as `rs/moq-net/benches/schedule.rs` reads kuic's scheduler, has no Cargo edge to it, so reuse `sh/rs/select.sh`'s cross-crate source-read selection rather than `cargo metadata` alone.
  - A change to the toolchain, `flake.lock`, the swole pin, or `sh/rs/instructions.sh` selects everything, as does a range whose two ends have different fingerprints. A full count took 189 minutes on the hosted runner at `--jobs 1`, since swole counts each CodSpeed bench five times. Run it at the runner's core count once [repeatable-instruction-counts](/quest/m3/repeatable-instruction-counts.md) makes counts load-independent, and record its time here. [bench-harness](/quest/m5/bench-harness.md) cuts it further.
- **Selection format.** `--benchmarks` takes full benchmark names (`rs/<pkg>/benches/<target>.rs::...`), not target names, and fails when none match. So either add a target selector to `sh/rs/instructions.sh` or expand targets to names. An empty selection skips the call.
- **Counting and bisecting.** `just rs instructions compare <base>` counts both ends from one worktree under `~/.cache/swole`, so paths and fingerprints match. `swole bisect <base> <head> --benchmarks <regressed>` names the first bad commit; map it to its PR from the squash commit's subject. swole's bisect fails on a regression spread over several commits. Report that as is, naming the commits it counted, rather than picking one.
- **Pin.** Bisect, base-result reuse, and the moved-function table need a swole newer than moq's pin, which was 266 commits behind swole's `main` on 2026-12-01. Bump it here; swole's harness and runner versions must match ([kixel-ai/swole#67](https://github.com/kixel-ai/swole/pull/67)), so bump `Cargo.lock`'s swole too if [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) has landed.
- **Artifact name.** Upload as its own `kixel-metrics-<suffix>`, as [nightly-batch](/quest/m3/ci/nightly-batch.md) asks, so it never overwrites Nightly's. Keep this upload when [quest-ci-post](/quest/m3/ci/quest-ci-post.md) drops the other `kixel-metrics*` uploads: the red-suites filer is to read its culprit PR and moved rows (the epic's Waiting).
- **Verification.** On the real surface, check three cases: a batch whose range touches no counted package skips the count; a range with a scratch regression names its PR; and a red batch run's range counts as tested, so the next batch counts only what landed after it, while a release-check run counts from the newest settled batch run ([release count](/quest/m3/landing-counts/release-count.md)) and never records into it.

Public API: none. Wire: none.

## Required

- [Nightly batches](/quest/m3/ci/nightly-batch.md) - batches Nightly and hands each suite its range
- [Every counted bench repeats its instruction count](/quest/m3/repeatable-instruction-counts.md) - a count that moves between runs of the same code would file false regressions
