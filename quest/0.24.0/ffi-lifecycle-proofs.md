# [M] Prove post-exporter moq-ffi cancellation and demand-release invariants with kla and Kani

## Goal

Exhaustively check `moq-ffi`'s post-exporter facade lifecycle with `kla` and `kla::live` in `cargo nextest` and prove `moq-ffi`'s own boundary conversions (durations, buffer slices, length bounds) with Kani (`just rs kani`, extended beyond `-p moq-net` to `-p moq-ffi`), proving that cancelling or dropping any facade consumer or subscription handle in any reachable state releases upstream `moq-net` demand without leaking registrations (preventing regressions like [moq-dev/moq#11042](https://github.com/moq-dev/moq/pull/11042)).

Non-goals: proving UniFFI-era `moq-ffi`, proving retiring `rs/libmoq`, duplicating proofs for `rust2-ffi`'s generated C callback-once delivery or opaque handle-table ABA safety (tracked upstream in [kixel-ai/rust2#1540](https://github.com/kixel-ai/rust2/issues/1540)), or adding standalone `.tla` specs.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on verification and coverage gaps):

- ✅ Gate FFI lifecycle proofs on `ffi-exporter` by placing this quest in `0.24.0` (which stays parked until `resplit-milestones` moves `ffi-exporter` into `0.23.0` and wires `0.24.0/README.md` to require `0.23.0/README.md`), so proofs target the shrunk `rust2-ffi` facade rather than UniFFI-era `moq-ffi` code (rejected: running proofs on UniFFI-era `moq-ffi` in `0.22.x-later` and rewriting them after `ffi-exporter`).

Implementation guidance:

- Extract pure state transitions for `moq-ffi`'s facade consumer/producer lifecycle (creation, active reads, cancel, drop, and shutdown) and verify with `kla` and `kla::live` in `cargo nextest`:
  - `CancelReleasesDemand`: cancelling or dropping any facade consumer or subscription handle in any reachable state releases upstream `moq-net` demand without leaking active registrations.
  - Include a negative-control mutant reproducing [moq-dev/moq#11042](https://github.com/moq-dev/moq/pull/11042) (cancelled consumer keeping demand alive) proving the model catches it.
- Add bounded `#[cfg(kani)]` harnesses in `moq-ffi` covering its own boundary conversions (durations, slices, length/error bounds), and extend `rs/justfile`'s `kani` recipe (currently `cargo kani -p moq-net --features fuzz`) to also run `-p moq-ffi` so Nightly checks them.
- Generated C callback-once delivery (`bool cancelled`, `user_data` cleanup) and generated handle-table ABA safety belong to `rust2-ffi`'s exporter and runtime, tracked upstream in [kixel-ai/rust2#1540](https://github.com/kixel-ai/rust2/issues/1540).
- Keep the `kla` tests fast enough for `just ci` and the Kani harnesses within Nightly's `kani` budget.

Public API: none. Wire: none.

## Related

- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter.md) - prerequisite breaking switch (sorts into `0.23.0`, ahead of `0.24.0`; `0.24.0/README.md` gates behind `0.23.0/README.md` once `resplit-milestones` lands)
- [kixel-ai/rust2#1540](https://github.com/kixel-ai/rust2/issues/1540) - upstream `kla`/Kani proofs for `rust2-ffi`'s generated callback-once delivery and handle-table ABA safety
- [Run ThreadSanitizer on moq-ffi, moq-audio, moq-transcode, and moq-relay](/quest/m3/tsan-ffi-media-relay.md) - dynamic race coverage across the FFI boundary
- [Run ASan, LSan, and UBSan on c/moq and cpp/moq in Nightly and release checks](/quest/0.22.x-later/c-cpp-asan-ubsan.md) - dynamic memory and leak checks across C and C++ callers
- [Prune redundant moq-ffi and binding tests to focus on FFI boundary contracts](/quest/0.24.0/prune-ffi-binding-tests.md) - trims duplicated protocol tests once FFI lifecycle contracts are covered
