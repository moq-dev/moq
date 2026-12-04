# [M] Share instrumented builds across Nightly fuzz targets in the same crate

## Goal

`.github/workflows/nightly.yml`'s 27 fuzz targets share one instrumented build, seed generation, and cached `cargo-fuzz` per crate instead of compiling the same crate from scratch per target, significantly cutting the ~348 runner-minutes per weekly fuzz run.

Non-goals: reducing fuzzing duration per target or moving fuzz into release checks.

## Plan

Tracked in [moq-dev/moq#10258](https://github.com/moq-dev/moq/issues/10258).

Today `.github/workflows/nightly.yml` spawns 27 independent matrix jobs on `ubuntu-24.04-arm`, each installing `cargo-fuzz`, regenerating seeds (`sh/rs/fuzz.sh`), and compiling an instrumented fuzz binary from scratch.

Steps:
- Compare running all targets of one fuzz crate on a single worker vs a per-crate build job uploading prebuilt instrumented binaries + seeds to per-target workers (keyed on resolved nightly rustc, target, and sanitizer flags, with pinned/cached `cargo-fuzz`).
- Implement the faster design in `.github/workflows/nightly.yml` and `sh/rs/fuzz.sh`, keeping workflow permissions read-only and recording before/after runner-minutes.

Public API: none. Wire: none.

## Closes

- [#10258](https://github.com/moq-dev/moq/issues/10258)
