# [M] Prove post-exporter moq-ffi handle, cancellation, and demand-release invariants with kla and Kani

## Goal

Exhaustively check `moq-ffi`'s post-exporter handle tables, async cancellation and drop transitions, and upstream `moq-net` demand release with `kla` (and Kani for bounded handle-table and ABI conversion boundaries), proving that cancelling or dropping any binding handle in any state releases upstream demand without leaking handles, double-freeing, or stranding the generated C callback (preventing regressions like [moq-dev/moq#11042](https://github.com/moq-dev/moq/pull/11042)).

Non-goals: proving UniFFI-era `moq-ffi`, proving retiring `rs/libmoq`, or adding standalone `.tla` specs.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on verification and coverage gaps):

- ✅ Gate FFI lifecycle proofs on `ffi-exporter` by placing this quest in `0.24.0` (which sequences behind `0.23.0` where `ffi-exporter` moves via `resplit-milestones`), so proofs target the shrunk `rust2-ffi` facade rather than UniFFI-era `moq-ffi` code (rejected: running proofs on UniFFI-era `moq-ffi` in `0.22.x-later` and rewriting them after `ffi-exporter`).

Implementation guidance:

- Extract pure state transitions for `moq-ffi`'s async handle lifecycle (consumer/producer creation, active reads, cancellation, handle drop, and runtime shutdown) and verify with `kla` and `kla::live` in `cargo nextest`:
  - `CancelReleasesDemand`: cancelling or dropping any consumer/subscription handle in any reachable state releases upstream `moq-net` demand without leaking active registrations.
  - `CallbackOnce`: every generated async task invokes its completion callback (`bool cancelled`) at most once and eventually once under fairness (`kla::live`), with no double-free of `user_data`.
  - Include a negative-control mutant reproducing [moq-dev/moq#11042](https://github.com/moq-dev/moq/pull/11042) (cancelled consumer keeping demand alive) proving the model catches it.
- Add bounded `#[cfg(kani)]` harnesses under `just rs kani` covering handle-table slot/generation ABA safety and FFI boundary conversions (durations, buffer slices, length bounds).
- Keep the `kla` tests fast enough for `just ci` and the Kani harnesses within Nightly's `kani` budget.

Public API: none. Wire: none.

## Related

- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter.md) - prerequisite breaking switch (sorts into `0.23.0`, ahead of `0.24.0`)
- [Run ThreadSanitizer on moq-ffi, moq-audio, moq-transcode, and moq-relay](/quest/m3/tsan-ffi-media-relay.md) - dynamic race coverage across the FFI boundary
- [Run ASan, LSan, and UBSan on c/moq and cpp/moq in Nightly and release checks](/quest/0.22.x-later/c-cpp-asan-ubsan.md) - dynamic memory and leak checks across C and C++ callers
- [Prune redundant moq-ffi and binding tests to focus on FFI boundary contracts](/quest/0.24.0/prune-ffi-binding-tests.md) - trims duplicated protocol tests once FFI lifecycle contracts are covered
