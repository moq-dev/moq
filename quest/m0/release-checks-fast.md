# [L] moq's release checks take about 20 minutes

## Goal

`release-checks.yml` ([release checks](/quest/m0/release-checks.md)) finishes in about 20 minutes of wall time on a candidate, down from the 142 minutes Nightly takes today. This is a target, not a hard gate. The checks run on our self-hosted `public` runner class rather than GitHub-hosted runners, except the macOS legs, which stay hosted. They hit the shared `mbx` remote compile cache, Quest's task-result cache, and the Nix binary cache, shard every suite longer than the target, and carry no slow signal-only work or emulated leg. No check is dropped from the release checks without moving to a signal tier.

## Plan

Decided 2026-12-01 (maintainer, cross-repo release model, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)):

- ✅ Aim the release checks at about 20 minutes on self-hosted runners with aggressive caching, without a hard limit (rejected: a hard 20-minute gate; running the full nightly unchanged). The maintainer, on backports: "CI shouldn't take longer than 20".
- ✅ Keep slow signal-only work (mutants, miri, fuzz, benches, long measurements) out of the release checks, in the weekly tier.
- ✅ Avoid emulation: run each leg on native hardware or move it to a signal tier.
- ✅ Drop x86_64 macOS from CI, the release checks, and release artifacts ([drop x86_64 macOS](/quest/m0/drop-x86-macos.md)).

Carried from 2026-11-30 (maintainer, kixel-ai/quest#1150): the Windows PC takes public release candidates' Windows legs, and macOS release legs stay on hosted runners.

Measured in Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) (`64ff4bb1d2`, 2026-11-30): 142 minutes of wall time and 2,545 job-minutes over 210 jobs; the other 11-30 scheduled runs took Interop 68, TS 49 (one job), Smoke 27, Instructions 189, and Video 1. Release-check members over 20 minutes, and what each does:

| Suite | Runner today | Min | Plan |
| ----- | ------------ | --- | ---- |
| `platform / macOS` | `macos-latest` | 79 | stays hosted; shard its build and tests (`just rs macos`, `macos-test`), with `mbx` hits |
| `features / Features (rs features)` | `ubuntu-24.04-arm` | 60+ (cancelled) | split by phase across self-hosted shards (below) |
| TS validation | `ubuntu-latest` | 49 | one job of sequential steps; one shard per step |
| `platform / Windows` | `windows-2022` | 47 | the Windows PC; shard |
| `Tests (test route-sweep)`, `(test route-race)` | `ubuntu-24.04-arm` | 30, 25 | shard by seed range |
| `moq-cli / release / Build macOS tarball` | `macos-latest` | 30 | the dry run ships nothing, so it may read `mbx` |
| `Gate` | `self-hosted, moq-queue` | 26 | task-cache hits for an unchanged tree; shard what misses |
| `moq-cli / release / Build Windows zip` | `windows-latest` | 25 | the Windows PC, with `mbx` |
| `libmoq / Build (aarch64-apple-darwin)` | `macos-latest` | 24 | `mbx` |
| `Release FFI / Shared moq-ffi` (macOS, iOS, Windows) | hosted | 15 to 23 | `mbx`; see [ffi-build-once](/quest/m3/ci/ffi-build-once.md) for the Python and Dart repeats |
| `Release FFI / Release Dart FFI / x86_64-apple-darwin`, `x86_64-apple-ios` | `macos-latest` | 14, 21 | `x86_64-apple-darwin` is deleted with x86_64 macOS; `x86_64-apple-ios` only if [drop x86_64 macOS](/quest/m0/drop-x86-macos.md)'s Waiting item drops it |

Moved out of the release checks to the weekly signal tier ([nightly batch](/quest/m0/nightly-batch.md)): TLA+ (72, 46), Audio quality (61), miri (55, 31), the benches (Rust supplemental 49, shared 47, targets 44, application tests 38, benchmark tests 25, relay session 21, io_uring 20; browser and binding runners 42 each; JS 13), `Tests (test route-bench)` (35), `Tests (test steady)` (34, a heap-growth soak of one broadcast), Rust coverage (27), fuzz (up to 29 a target), the mesh replays (22, 19), `Tests (test drill-sensitivity)` (19, a mutation sweep), and the time-based audits. Interop, quic-interop (53 to 65), ietf-conformance (30), and Smoke (27) are batch signal and never gate. Mutants already left Nightly in [moq-dev/moq#9913](https://github.com/moq-dev/moq/pull/9913), so there is no sweep left to move.

Features, measured from the `checks:` lines of its 11-30 log: `net-features` 4 min, `coroutines` and per-crate docs 10, `quic-features` 1, `media-features` 14, the moq-cli capture tests and other crate checks 9, workspace clippy and docs 6, and the workspace nextest 12 minutes compiling before 14,322 tests (cancelled 2 minutes in). The job grew from 42 minutes on 11-20 ([44767045952](https://github.com/moq-dev/moq/actions/runs/44767045952)) to 56 on 11-29 ([46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323)), with no single culprit PR, and B2 answered `503 SlowDown` through the 11-30 run. Split it along those phases (the workflow already has a one-entry `recipe` matrix), and delete any phase that repeats a build or test another release check already runs on the same tree (the workspace nextest against `Tests`, the docs against Gate) rather than moving it.

Emulated legs, and where each goes:

- `android / Android emulator` (an x86_64 AVD under KVM on a hosted runner, 3 min) runs moq-video's MediaCodec tests. No Android phone is attached to a runner, so it moves to batch signal. `just rs android-test` already runs on a local phone.
- `runner-vm / check` (a NixOS VM test under qemu with KVM, 4 min) tests the runner image, not a release candidate, so it moves to batch signal scoped to `nix/runner/`.
- No other leg emulates. The aarch64 Linux legs run on native `ubuntu-24.04-arm`, and the armv7 moq-cli build cross-compiles without running anything.

Caching:

- `mbx`: the self-hosted shards and every dry-run build read and write it. The publish wrappers keep compiling shipped binaries from source without `mbx`, as `release-ffi.yml`'s comment requires; only the release checks' dry-run builds read it, through an input of the shared build workflow that the publish wrapper leaves off.
- Quest's task-result cache: a shard whose inputs match a cached passing result reports it without rerunning, so a release candidate whose tree matches one already checked (a promotion right after a batch, or a rerun) costs little. A tag on a commit the `release` queue already checked does not rerun the checks at all: its publish wrapper reads the queue's evidence ([release checks](/quest/m0/release-checks.md)).
- Nix: the dev shell comes from `nix.moq.dev` ([Cache warms once per batch](/quest/m3/ci/cache-per-batch.md)). A release check that misses it builds the shell once per runner and keeps it in the host's store.

Measure the release checks' wall time on three candidates after each step lands, and record it here.

Public API: none. Wire: none.

## Related

- [Nightly batches scoped to what changed](/quest/m0/nightly-batch.md) - the tiers this moves suites into
- [Nightly compiles each moq-ffi library once](/quest/m3/ci/ffi-build-once.md) - the release dry runs' repeated builds
