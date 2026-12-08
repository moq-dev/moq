# [M] Run ASan, LSan, and UBSan on c/moq and cpp/moq in Nightly and release checks

## Goal

Nightly and the release checks build and run `c/moq` (`c/moq/test/probe.c`) and `cpp/moq` (`cpp/moq/test/probe.cpp`) under AddressSanitizer, LeakSanitizer, and UndefinedBehaviorSanitizer beside `OBS TSan`, catching memory-safety UB and handle/callback leaks across the C and C++ FFI boundary before release, and `sh/rs/miri.sh` adds `moq-net`'s `util::cell` (`SendCell`) to the weekly Miri pass.

Non-goals: instrumenting retiring `rs/libmoq` (`0.22.x` only), duplicating `tsan-ffi-media-relay`'s ThreadSanitizer coverage, or gating per-PR `just ci` on sanitizer builds.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on verification and coverage gaps):

- ✅ Add ASan/LSan/UBSan on `c/moq` and `cpp/moq` now in `0.22.x-later` rather than waiting for `ffi-exporter`, so C/C++ boundary UB and leaks are caught immediately and the harness carries over to `rust2-ffi` (rejected: gating C/C++ sanitizers on `ffi-exporter` in `0.24.0`).
- ✅ Skip retiring `rs/libmoq`, run ASan/LSan/UBSan as a Nightly batch and release-check member beside `OBS TSan`, and fold `moq-net::util::cell::SendCell` into existing weekly Miri (rejected: weekly/signal-only for ASan/LSan/UBSan; instrumenting retiring `rs/libmoq` C fixtures).

Implementation guidance:

- Add sanitizer check recipes in `c/justfile` and `cpp/justfile` (or a sanitizer mode in `sh/c/check.sh` and `sh/cpp/check.sh`) that compile and link the C and C++ probes (and the `c/moq` and `cpp/moq` wrapper sources) with `-fsanitize=address,undefined -fno-omit-frame-pointer` (LSan enabled by default on Linux) against the `moq-ffi` library, failing loudly on any ASan, LSan, or UBSan error.
- Decide cleanly how the sanitizer runtime links across the C/C++ consumer and Rust `moq-ffi` staticlib (either instrumenting `moq-ffi` with `-Zsanitizer=address` on nightly when needed for Rust-side allocations, or linking Clang/GCC's ASan+LSan+UBSan runtime cleanly around C/C++ callers and verifying with a negative-control leak and out-of-bounds read test that both ASan and LSan fire).
- Fix any real leaks or UB surfaced in `c/moq`, `cpp/moq`, or `moq-ffi` rather than suppressing them; if an external native dependency (such as OpenH264 or aws-lc) requires a narrow LSan suppression, document the exact symbol and reason in a checked-in `.supp` file.
- Wire the new sanitizer lane into `.github/workflows/nightly.yml` (on Linux, beside `OBS TSan`) and update `/quest/m3/ci/release-checks.md` / `.github/workflows/release-checks.yml` (whichever is live) and `/quest/m3/ci/nightly-batch.md` so it runs as a batch and release-check member.
- Extend `sh/rs/miri.sh`'s `moq-net` filter to include `test(/^util::/)` so `rs/moq-net/src/util/cell.rs` (`SendCell`) runs under strict Miri weekly alongside `model::frame` and `path`.

Public API: none. Wire: none.

## Hosts

- linux - ASan/LSan/UBSan lane and Miri pass

## Related

- [Run ThreadSanitizer on moq-ffi, moq-audio, moq-transcode, and moq-relay](/quest/m3/tsan-ffi-media-relay.md) - sibling TSan coverage excluding retiring `rs/libmoq`
- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter.md) - replaces UniFFI C/C++ bindings; this sanitizer lane carries over
- [Every release candidate runs moq's release checks](/quest/m3/ci/release-checks.md) - release-check membership alongside `OBS TSan`
- [Nightly batches scoped to what changed](/quest/m3/ci/nightly-batch.md) - batch vs weekly tier placement
