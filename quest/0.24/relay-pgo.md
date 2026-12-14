# [M] Evaluate Profile-Guided Optimization on moq-relay

## Goal

Measure Profile-Guided Optimization (PGO) on Linux `moq-relay` release builds (trained on `just bench-relay` workloads) across at least 5 alternating A/B trials, and wire PGO into `.github/workflows/release-binary.yml` and `.github/workflows/docker.yml` for Linux `moq-relay` builds if and only if PGO delivers a verified `>= 5%` relay CPU reduction past noise.

Non-goals: PGO on PRs or the merge queue, `moq-cli` or FFI libraries, Windows/macOS builds, or post-link BOLT optimization.

## Plan

Decided 2026-12-13 (maintainer, `/quest-plan` from MsQuic research): ✅ measure PGO on `moq-relay` (trained on `bench-relay` workloads) and wire it into Linux release builds in `release-binary.yml` and `docker.yml` only if it clears a `>= 5%` CPU win (rejected: also PGO-ing `moq-cli`; local-only measurement without release workflow integration).

Why: MsQuic ships PGO-optimized builds trained on throughput/RPS/HPS workloads (`docs/PGO.md`), commonly recovering 10–20% CPU on branch-heavy QUIC/TLS/routing state machines with zero source complexity. Neither PRs nor the merge queue run `release-binary.yml` or `docker.yml`, though `.github/workflows/nightly.yml` (`release-moq-relay` and `release-docker`) exercises both nightly, so nightly build time and runner cost must be weighed alongside the CPU win.

Implementation guidance:
1. **Repeatable local PGO build and measurement**:
   - Add a `just` / `bench/` recipe that builds two release `moq-relay` binaries with identical Cargo features, LTO, and codegen-units: baseline vs PGO (`RUSTFLAGS="-Cprofile-generate=..."` -> train on representative `just bench-relay` `chat`, `fanout`, and `video` workloads over `quic` -> merge with rustup `llvm-tools`'s `llvm-profdata merge` -> rebuild with `RUSTFLAGS="-Cprofile-use=... -Cllvm-args=-pgo-warn-missing-function"`).
   - Reuse `bench/run.sh` (extending it if needed to accept prebuilt baseline and PGO binaries) for at least 5 alternating A/B trials under `/tmp/moq-bench.lock` on a quiet Linux host, reporting median and range for relay CPU/frame, throughput, binary size, and build time, plus error counts.
2. **Decision gate (`>= 5%` CPU win past noise)**:
   - **If `< 5%` or within noise**: do not complicate release workflows; record the measured table in the PR, drop the workflow edits, and delete this quest.
   - **If `>= 5%` past noise**:
     - First verify that the instrumented and profile-use builds link and run cleanly through `cargo zigbuild --target "$TARGET.2.34"` (`.github/workflows/release-binary.yml:105`) on both native Linux runners (`x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`, skipping cross-compiled targets).
     - Wire PGO into `.github/workflows/release-binary.yml` (scoped to `CRATE == 'moq-relay'`) and into the Docker/flake build (`Dockerfile:29` builds via `nix build .#moq-relay` from `nix/overlay.nix:67`, so pass the externally trained profile into the Nix derivation rather than assuming `docker.yml` invokes `cargo` directly), factoring in nightly dry-run cost from `.github/workflows/nightly.yml` (`release-moq-relay` and `release-docker`).
     - Ensure `llvm-tools` comes from the pinned `rust-toolchain.toml` toolchain and verify the PGO-built `moq-relay` binary directly (e.g., running a `just bench-relay` smoke round against the PGO binary plus the release workflow's packaging check).

Public API: none. Wire: none.

## Hosts

- linux - target `moq-relay` release/Docker builds and `bench-relay` profiling are Linux-only

## Related

- [Cross-stack draft-banks-quic-performance (ALPN perf) benchmark harness](/quest/0.24/quic-perf-harness.md) - complementary transport-level cross-stack benchmark
