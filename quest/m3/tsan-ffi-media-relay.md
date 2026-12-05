# [M] Run ThreadSanitizer on moq-ffi, moq-audio, moq-transcode, and moq-relay

## Goal

Extend the Nightly x86_64 ThreadSanitizer lane beyond `kio` (and `moq-net`, covered by [miri-seeds-tsan](/quest/m3/miri-seeds-tsan.md)) to cover the highest-risk multi-threaded, FFI, and real-time audio/video crates: `moq-ffi` (and generated C bindings once [ffi-exporter](/quest/m3/ffi-exporter.md) replaces retiring `rs/libmoq`), `moq-audio`, `moq-transcode`, and `moq-relay`. Catch real data races across FFI callback boundaries, lock-free audio rings, transcode pipelines, and relay fanout without adding instrumentation shims to production code.

Non-goals: duplicating `moq-net`'s Miri-seeds and TSan setup ([miri-seeds-tsan](/quest/m3/miri-seeds-tsan.md)), instrumenting hand-written `rs/libmoq` (which retires after `0.22.0`), or gating PR `just ci` on `-Zbuild-std` TSan builds (Nightly owns TSan).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works):

- ✅ Extend TSan coverage to `moq-ffi`, `moq-audio`, `moq-transcode`, and `moq-relay` in `m3` (rejected: leaving TSan limited to `kio` and `moq-net`, where FFI callback drops, audio worklet/ring threads, transcode worker pools, and relay multi-task state currently have zero sanitizer coverage).

Implementation steps:

- Reuse the `-Zsanitizer=thread -Zbuild-std` recipe pattern in `sh/rs/tsan.sh` (and Nightly's x86_64 `rs tsan` lane) to run library and multi-threaded integration tests for:
  - `rs/moq-ffi` (handle creation, concurrent callbacks, shutdown/drop races across the FFI boundary; include the generated C binding crate once [ffi-exporter](/quest/m3/ffi-exporter.md) lands)
  - `rs/moq-audio` (lock-free audio ring, jitter/resampler threads, concurrent producer/consumer teardown)
  - `rs/moq-transcode` (multi-threaded decode/encode/ABR rung pipeline tests that do not require GPU hardware)
  - `rs/moq-relay` (concurrent publish/subscribe/cluster routing, cache eviction, and shutdown tests)
- Triage and fix any real data races exposed (rather than suppressing them). If an external C library (such as an uninstrumented codec/FFmpeg library) produces a verified false positive, isolate the suppression narrowly with a comment naming the external library and why it is a false positive, or exclude only the external-C-only test target while keeping all pure-Rust/FFI-boundary tests under TSan.
- Verify Nightly wall-clock runtime stays reasonable and note in `sh/rs/tsan.sh` docs that TSan is dynamic evidence (coverage depends on exercised concurrent schedules), not an exhaustive proof.

Public API: none. Wire: none.

## Related

- [moq-net Miri seeds and ThreadSanitizer](/quest/m3/miri-seeds-tsan.md) - establishes the `sh/rs/tsan.sh` pattern for `moq-net`
- [FFI close wakes outside locks](/quest/m3/ffi-close-wakes-outside-locks.md) - related FFI shutdown/locking correctness work
- [Static agent guardrails and kio debug lock-order detector](/quest/m3/agent-guardrails.md) - catches lock-order deadlocks deterministically alongside TSan's data-race checks
