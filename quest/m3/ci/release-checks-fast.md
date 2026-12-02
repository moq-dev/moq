# [L] moq's release checks take about 20 minutes

## Goal

`release-checks.yml` ([release checks](/quest/m0/release-checks.md)) finishes in about 20 minutes of wall time on a candidate, down from the 142 minutes Nightly takes today. This is a target, not a hard gate. The checks run on our self-hosted `public` runner class rather than GitHub-hosted runners, except the macOS legs, which stay hosted. They hit the shared `mbx` remote compile cache, Quest's task-result cache, and the Nix binary cache, and shard every suite longer than the target. Every suite the release checks leave out runs in a `batch` or `weekly` tier of [nightly batch](/quest/m3/ci/nightly-batch.md).

## Plan

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)):

- ✅ Aim the release checks at about 20 minutes on self-hosted runners with aggressive caching, without a hard limit (rejected: a hard 20-minute gate; running the full nightly unchanged). The maintainer, on backports: "CI shouldn't take longer than 20".
- ✅ Keep slow signal-only work (mutants, miri, fuzz, benches, long measurements) out of the release checks, in the weekly tier.
- ✅ Drop x86_64 macOS from CI, the release checks, and release artifacts ([drop x86_64 macOS](https://github.com/moq-dev/moq/pull/10302)).

Carried from 2026-11-30 (maintainer, [kixel-ai/quest#1150](https://github.com/kixel-ai/quest/pull/1150)): the Windows PC takes public release candidates' Windows legs, and macOS release legs stay on hosted runners.

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)): ✅ keep the plan: 6-hour signal-only batches, and one reusable `release-checks.yml` of about 20 minutes that `release`'s merge queue and the publishers run on every candidate (rejected: dropping it and keeping today's `nightly.yml` and `release-gate.yml`). This quest closes the issue once the release checks, the batches, Cache's cadence, and the x86_64 macOS drop it requires have landed.

Agent: m3, in the ci epic, since a slow release check blocks no release. [Features finishes inside its job limit](/quest/m0/nightly/features-limit.md) stays in m0, since a Features run cancelled at its limit fails every candidate.

Measured in Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) (`64ff4bb1d2`, 2026-11-30): 142 minutes of wall time and 2,545 job-minutes over 210 jobs; the other 11-30 scheduled runs took TS 49 (one job) and Video 1. Release-check members over 20 minutes, and what each does:

| Suite | Runner today | Min | Plan |
| ----- | ------------ | --- | ---- |
| `platform / macOS` | `macos-latest` | 79 | stays hosted; shard its build and tests (`just rs macos`, `macos-test`), with `mbx` hits |
| `features / Features (rs features)` | `ubuntu-24.04-arm` | 60+ (cancelled) | [features-limit](/quest/m0/nightly/features-limit.md) splits it by phase; move the shards to self-hosted runners |
| TS validation | `ubuntu-latest` | 49 | one job of sequential steps; one shard per step |
| `platform / Windows` | `windows-2022` | 47 | the Windows PC; shard |
| `Tests (test route-sweep)`, `(test route-race)` | `ubuntu-24.04-arm` | 30, 25 | shard by seed range |
| `moq-cli / release / Build macOS tarball` | `macos-latest` | 30 | the dry run ships nothing, so it may read `mbx` |
| `Gate` | `ubuntu-24.04-arm` | 26 | task-cache hits for an unchanged tree; shard what misses |
| `moq-cli / release / Build Windows zip` | `windows-latest` | 25 | the Windows PC, with `mbx` |
| `libmoq / Build (aarch64-apple-darwin)` | `macos-latest` | 24 | `mbx` |
| `Release FFI / Shared moq-ffi` (macOS, iOS, Windows) | hosted | 15 to 23 | `mbx`; the Python and Dart repeats wait for [ffi-exporter](/quest/m3/ffi-exporter.md) |
| `Release FFI / Release Dart FFI / x86_64-apple-darwin`, `x86_64-apple-ios` | `macos-latest` | 14, 21 | deleted by [drop x86_64 macOS](https://github.com/moq-dev/moq/pull/10302) |

Instructions counts its range from its newest tested run, usually a few landings ([the release count](/quest/m3/landing-counts/release-count.md)); a toolchain or pin bump counts everything and takes longer. Record both times here.

Caching and dependency decoupling:

- FFI consumer decoupling (folded 2026-12-02 from [moq-dev/moq#10257](https://github.com/moq-dev/moq/issues/10257), maintainer `/quest-import`): trace which artifacts each downstream FFI consumer actually downloads and restructure the workflows so consumers do not block on whole matrices or whole reusable workflows (`needs` cannot wait on one matrix leg or one job inside another workflow):
  - In `.github/workflows/release-ffi.yml`, split the `x86_64-unknown-linux-gnu` build into its own job so `bindings` waits only on that Linux job (~14 min instead of ~87 min for the Apple targets) when Linux is requested, while retaining the source-build fallback for Apple-only Swift dispatches that do not build Linux.
  - Decouple `release-c` and `release-cpp` from waiting on the entire `release-shared-ffi` reusable workflow **and** remove the whole-`native` matrix wait before `cpp-native` in `.github/workflows/release-shared-ffi.yml` (carry the per-target dependency end to end through native build, installed-consumer check, and C/C++ packaging so Linux C/C++ does not wait on iOS/macOS builds), keeping validation evidence attached to the artifacts.
- `mbx`: the self-hosted shards and every dry-run build read and write it. The publish wrappers keep compiling shipped binaries from source without `mbx`, as `release-ffi.yml`'s comment requires; only the release checks' dry-run builds read it, through an input of the shared build workflow that the publish wrapper leaves off.
- Quest's task-result cache: a shard whose inputs match a cached passing result reports it without rerunning, so a candidate whose tree matches one already checked (a promotion right after a batch, or a rerun) costs little. A tag on a commit the `release` queue already checked does not rerun the checks at all: its publish wrapper reads the queue's evidence ([release checks](/quest/m0/release-checks.md)).
- Nix: the dev shell comes from `nix.moq.dev` ([Cache warms once per batch](/quest/m3/ci/cache-per-batch.md)). A release check that misses it builds the shell once per runner and keeps it in the host's store.

Measure the release checks' wall time on three candidates after each step lands, and record it here.

Public API: none. Wire: none.

## Required

- [Every release candidate runs moq's release checks](/quest/m0/release-checks.md) - the workflow this speeds up
- [Features finishes inside its job limit](/quest/m0/nightly/features-limit.md) - the phase split whose shards move here
- [Nightly batches scoped to what changed](/quest/m3/ci/nightly-batch.md) - the tiers the left-out suites run in
- [Cache warms once per batch](/quest/m3/ci/cache-per-batch.md) - the dev shell the checks substitute

## Closes

- [#10164](https://github.com/moq-dev/moq/issues/10164)
- [#10257](https://github.com/moq-dev/moq/issues/10257)

## Related

- [kixel-ai/quest's release checks speed](https://github.com/kixel-ai/quest/blob/7f7bdef44108ff79d1d4b9e10804eb83a43ed44c/quest/m0/ci/release-checks-speed.md) - the same target in Quest's own CI
