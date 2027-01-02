# [L] moq's release checks take about 20 minutes

## Goal

`quest test --tier release-gate --all` ([release checks](/quest/0.24/release-checks.md)) finishes in about 20 minutes of wall time on a candidate, down from the 142 minutes Nightly takes today. This is a target, not a hard gate. Cut underlying compile and test runtime first (parallel single-shell suites, aligned/parallel `rattle-rust` harnesses, fast platform tests, and reduced serial Cargo startups); treat runner sharding and shared caches (`mbx`, Quest task-result cache, Nix binary cache) as secondary scaling layers rather than substitutes for fast suites. Every other suite the release checks leave out runs in a `batch` or `weekly` tier of [nightly batch](/quest/0.24/nightly-batch.md) (except `cache.yml`, which stays on `push: [main]` per [moq-dev/moq#11296](https://github.com/moq-dev/moq/pull/11296)).

## Plan

Updated 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ re-anchored so underlying suite/build runtime fixes ([ci-rattle-rust-parallel-and-profile-alignment.md](/quest/0.22.0/ci-rattle-rust-parallel-and-profile-alignment.md), [ci-parallel-ts-and-platform-test-speed.md](/quest/0.22.0/ci-parallel-ts-and-platform-test-speed.md), and [ci-platform-test-speed.md](/quest/0.22.0/ci-platform-test-speed.md)) land ahead of sharding/caching workarounds, and any remaining >20 min suite is profiled for root causes (e.g., serial Cargo startups in `features`, `lto = "fat"` / `codegen-units = 1` on dry-run release builds) before adding shards or cache layers.

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)):

- ✅ Aim the release checks at about 20 minutes on self-hosted runners with aggressive caching, without a hard limit (rejected: a hard 20-minute gate; running the full nightly unchanged). The maintainer, on backports: "CI shouldn't take longer than 20".
- ✅ Keep slow signal-only work (miri, fuzz, benches, long measurements) out of the release checks, in the weekly tier.
- ✅ Drop x86_64 macOS from CI, the release checks, and release artifacts ([drop x86_64 macOS](https://github.com/moq-dev/moq/pull/10302)).

Carried from 2026-11-30 (maintainer, [kixel-ai/quest#1150](https://github.com/kixel-ai/quest/pull/1150)): the Windows PC takes public release candidates' Windows legs, and macOS release legs stay on hosted runners.

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)): ✅ keep the plan: signal-only batches (daily since 2026-12-23), and release checks of about 20 minutes that the release branch's queue and the publishers verify on every candidate (retargeted on 2026-12-27 from a moq-owned `release-checks.yml` to `quest.toml`'s `release-gate` tier on `stable`; rejected: dropping it and keeping today's `nightly.yml` and `release-gate.yml`). This quest closes the issue once the release checks, the batches, Cache's cadence, and the x86_64 macOS drop it requires have landed.

Agent: m3, in the ci epic, since a slow release check blocks no release. Features finishes inside its job limit stayed in m0, since a Features run cancelled at its limit fails every candidate.

Measured in Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) (`64ff4bb1d2`, 2026-11-30): 142 minutes of wall time and 2,545 job-minutes over 210 jobs; the other 11-30 scheduled runs took TS 49 (one job) and Video 1. Release-check members over 20 minutes, and what each does:

| Suite | Runner today | Min | Plan |
| ----- | ------------ | --- | ---- |
| `platform / macOS` | `macos-latest` | 79 | stays hosted; shard its build and tests (`just rs macos`, `macos-test`), with `mbx` hits |
| `features / Features (rs features)` | `ubuntu-24.04-arm` | 60+ (cancelled) | split into five shards (`just rs features <shard>`); move the shards to self-hosted runners |
| TS validation | `ubuntu-latest` | 49 baseline, 7.7 measured locally | one `ts-parallel` step per job with eight case slots; retain the seven 120-second drift checks and remeasure on the release runner |
| `platform / Windows` | `windows-2022` | 47 | the Windows PC; shard |
| `Tests (test route-sweep)`, `(test route-race)` | `ubuntu-24.04-arm` | 30, 25 | shard by seed range |
| `moq-cli / release / Build macOS tarball` | `macos-latest` | 30 | the dry run ships nothing, so it may read `mbx` |
| `Gate` | `ubuntu-24.04` | 64 ([2026-12-24](https://github.com/moq-dev/moq/actions/runs/51600869660)) | task-cache hits for an unchanged tree; shard what misses |
| `moq-cli / release / Build Windows zip` | `windows-latest` | 25 | the Windows PC, with `mbx` |
| `libmoq / Build (aarch64-apple-darwin)` | `macos-latest` | 24 | `mbx` |
| `Release FFI / Shared moq-ffi` (macOS, iOS, Windows) | hosted | 15 to 23 | `mbx`; Python wheel repeats stay on `maturin`/UniFFI until `kixel-ai/rattle2` `snek ffi` v2 (`quest/m18/README.md`) replaces UniFFI |
| `Release FFI / Release Dart FFI / x86_64-apple-darwin`, `x86_64-apple-ios` | `macos-latest` | 14, 21 | deleted by [drop x86_64 macOS](https://github.com/moq-dev/moq/pull/10302) |

Caching and dependency decoupling:

- Platform suite fan-out and Rust test sharding (folded 2026-12-24 from [moq-dev/moq#13751](https://github.com/moq-dev/moq/issues/13751)): `.github/workflows/platform.yml` currently runs every suite strictly serially inside monolithic `Windows` and `macOS` jobs. In run [51640695924](https://github.com/moq-dev/moq/actions/runs/51640695924) (39m09s wall; ~97 job-hrs/30d combined across standalone `Platform` and `Nightly / platform`):
  - `Windows` (39m04s / 2,344 s): `Rust compile` (670 s) -> `Rust tests` (1,020 s) -> `C` (344 s) -> `C++` (185 s).
  - `macOS` (36m34s / 2,194 s): `Rust compile` (566 s) -> `Rust tests` (1,072 s) -> `Swift simulator check` (130 s) -> `Swift` (326 s).
  - Shard `just rs windows-test` and `just rs macos-test` across 2 parallel runners via `cargo nextest --partition hash:1/2` and `2/2` (~17m -> ~8.5m).
  - Split Windows `C` + `C++` and macOS `Swift` + `Swift simulator check` into separate parallel jobs instead of waiting behind Rust tests, and path-scope them on `release` pushes so unrelated changes skip them.
  - Windows' `mbx` keys are stable: rebuilding Nightly [53158764168](https://github.com/moq-dev/moq/actions/runs/53158764168)'s commit got 1,201 hits and no misses for `just rs windows --all`, in 270 s. So a shard restores what `main`'s last Nightly built and compiles only what changed since; the tests and the C and C++ jobs' `moq-ffi` are separate builds.
  - Update `platform.yml`'s `post` job (`needs`, per-shard/per-suite JUnit artifact names replacing `junit-windows-${{ github.run_attempt }}` / `junit-macos-${{ github.run_attempt }}`, and report aggregation before `just gh ci-post`).
- FFI consumer decoupling (folded 2026-12-02 from [moq-dev/moq#10257](https://github.com/moq-dev/moq/issues/10257), maintainer `/quest-import`): trace which artifacts each downstream FFI consumer actually downloads and restructure the workflows so consumers do not block on whole matrices or whole reusable workflows (`needs` cannot wait on one matrix leg or one job inside another workflow):
  - In `.github/workflows/release-ffi.yml`, split the `x86_64-unknown-linux-gnu` build into its own job so `bindings` waits only on that Linux job (~14 min instead of ~87 min for the Apple targets) when Linux is requested, while retaining the source-build fallback for Apple-only Swift dispatches that do not build Linux.
  - Decouple `release-c` and `release-cpp` from waiting on the entire `release-shared-ffi` reusable workflow **and** remove the whole-`native` matrix wait before `cpp-native` in `.github/workflows/release-shared-ffi.yml` (carry the per-target dependency end to end through native build, installed-consumer check, and C/C++ packaging so Linux C/C++ does not wait on iOS/macOS builds), keeping validation evidence attached to the artifacts.
- `mbx`: the self-hosted shards and every dry-run build read and write it. The publish wrappers keep compiling shipped binaries from source without `mbx`, as `release-ffi.yml`'s comment requires; only the release checks' dry-run builds read it, through an input of the shared build workflow that the publish wrapper leaves off.
- Quest's task-result cache: a shard whose inputs match a cached passing result reports it without rerunning, so a candidate whose tree matches one already checked (a promotion right after a batch, or a rerun) costs little. A tag on a commit the `release` queue already checked does not rerun the checks at all: its publish wrapper reads the queue's evidence ([release checks](/quest/0.24/release-checks.md)).
- Nix: the dev shell comes from `nix.moq.dev` (debounced on `push: [main]` per [moq-dev/moq#11296](https://github.com/moq-dev/moq/pull/11296)). A release check that misses it builds the shell once per runner and keeps it in the host's store.

Measure the release checks' wall time on three candidates after each step lands, and record it here.

Public API: none. Wire: none.

## Required

- [Every release candidate runs moq's release checks](/quest/0.24/release-checks.md) - the `release-gate` tier this speeds up
- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - the tiers the left-out suites run in

## Closes

- [#10164](https://github.com/moq-dev/moq/issues/10164)
- [#10257](https://github.com/moq-dev/moq/issues/10257)
- [#13751](https://github.com/moq-dev/moq/issues/13751)

## Related

- [Align rattle-rust harness profiles/versions and parallelize non-Miri runs](/quest/0.22.0/ci-rattle-rust-parallel-and-profile-alignment.md) - cuts underlying `rattle-rust` compile and run wall time before sharding
- [Parallelize MPEG-TS validation](/quest/0.22.0/ci-parallel-ts-and-platform-test-speed.md) - cuts underlying TS test wall time before sharding
- [Profile and fix slow Windows/macOS Rust platform tests](/quest/0.22.0/ci-platform-test-speed.md) - cuts platform test wall time before sharding
- [kixel-ai/quest's release checks speed](https://github.com/kixel-ai/quest/blob/7f7bdef44108ff79d1d4b9e10804eb83a43ed44c/quest/m0/ci/release-checks-speed.md) - the same target in Quest's own CI
