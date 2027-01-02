# [M] Parallelize TS validation and fix slow Windows/macOS Rust tests

## Goal

Profile and fix the underlying runtime bottlenecks in `.github/workflows/ts.yml` (`ts` and `coverage` jobs, 49 min wall time running 25+ serial `nix develop` invocations on 1 core) and in `platform / Windows` and `platform / macOS` Rust tests (1,020 s / 1,072 s = 17+ min for just 7 crates) so these suites approach host core-utilization limits on a single runner instead of relying on multi-runner sharding and caching to hide slowness.

Non-goals: deleting test coverage or loosening MPEG-TS / platform assertions (in particular, keep `.github/workflows/ts.yml`'s `--sim`/`--rate` `--duration 120` clock-drift checks intact since 30 ppm drift measurement requires a minute's sample); replacing all `release-checks-fast.md` runner/cache architecture (tracked in [release-checks-fast.md](/quest/0.24/release-checks-fast.md)); rewriting the 396 real-time-waiting Linux/macOS Rust tests already owned by strict-tests.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ attack why `ts.yml` takes 49 min and why 7-crate Windows/macOS Rust test suites take 17+ min directly rather than only sharding them in `release-checks-fast.md`.

### Verified baseline

- **TS validation (`.github/workflows/ts.yml`, `ts` and `coverage` jobs)**: run 52127619962 measured `TS validation` at **2,016 s (33m36s)** and `coverage` at **1,116 s (18m36s)**. The per-step records showed independent FFmpeg/TSDuck/libsrt/relay cases serialized behind one `nix develop` invocation per step. The five validation and two coverage `--duration 120` cases already pass `--sim` or `--rate` (which implies `--sim`), so they remain simulated clock-drift checks.
- **Platform Rust tests**: run 53228318200 measured the Windows test step at **652 s (10m52s)** and macOS at **1,088 s (18m08s)**. On the current `origin/main` Windows checkout, a warm `quest gate just rs windows-test` completed in **44.2 s** after the required cold gate completed in **287 s**. `host-load pick moq --platform macos --mode check` reported `mini` overloaded, so no trustworthy macOS local profile was available.

The TS change is complete and keeps all cases and assertions. The platform half is parked for a separate measurement because the available macOS host was overloaded and the current Windows checkout did not reproduce the historical slow tail.

### Physics floor & approach

- **Hardware floor**: On an 8-16 core runner, entering `nix develop .#rs` once and running independent TS scenarios concurrently across available cores should collapse wall time toward the longest single non-splittable case plus setup overhead (targeting ~5-10 min instead of 49 min). On Windows/macOS, profiling per-test nextest durations should identify the handful of slow/real-time/serial tests dominating the 17-minute tail and cut single-runner test time several-fold before any sharding is considered.
- **Implementation**:
  Parked: platform profiling and changes need an idle macOS host and a reproducible Windows slow case. The TS portion is implemented below.

  1. **Profile and parallelize TS validation (`test/ts/`, `.github/workflows/ts.yml`)**:
     - Time every step in both `ts` and `coverage` jobs first to identify the real wall-time limiters (real-time `tsp -P regulate`/libsrt cases, FFmpeg encode/decode steps, repeated `nix develop` startup, or heavy simulated runs).
     - Enter `nix develop .#rs` once per job and run independent `just test ts` cases concurrently across available CPU cores (each using isolated temp dirs and ephemeral/assigned ports, with deterministic aggregate failure reporting), preserving every simulated `--duration 120` clock-drift gate (`ts.yml:238-239`).
  2. **Profile and fix slow Windows & macOS Rust tests** (parked as a separate follow-up):
     - Capture per-test durations from `just rs windows-test` (Windows host) and `just rs macos-test` (macOS host), rank the top wall-time / CPU-time offenders, and fix their root causes (e.g., unnecessary real-time waits, debug-mode unoptimized media loops, redundant fixture rebuilds, or single-threaded serialization) without weakening assertions or duplicating strict-tests work.
  3. **Verify**: The TS paired local measurements are **460.6 s** for validation and **225.8 s** for coverage with eight case slots. The platform paired wall time and CPU utilization remain unmeasured on macOS and are left to the parked follow-up. Run `just ci` before landing.

Public API: none. Wire: none.

## Related

- [moq's release checks take about 20 minutes](/quest/0.24/release-checks-fast.md) - downstream release-check wall-time goal
- [Align rattle-rust harness profiles/versions and parallelize non-Miri runs](/quest/0.22.0/ci-rattle-rust-parallel-and-profile-alignment.md) - sibling CI root-cause quest for `rattle-rust` harnesses

## Hosts

- linux - single-shell parallel TS validation benchmarks and tests
- macos - profile and verify `just rs macos-test` runtime reductions
- windows - profile and verify `just rs windows-test` runtime reductions
