# [M] Prove post-exporter moq-ffi cancellation and demand-release invariants with klaw and Kani

## Goal

Exhaustively check `moq-ffi`'s post-exporter facade lifecycle with `klaw` and `klaw::live` in `cargo nextest` and prove `moq-ffi`'s own boundary conversions (durations, buffer slices, length bounds) with Kani (`just rs kani moq-ffi`, its own Nightly matrix job), proving that cancelling or dropping any facade consumer or subscription handle in any reachable state releases upstream `moq-net` demand without leaking registrations (preventing regressions like [moq-dev/moq#11042](https://github.com/moq-dev/moq/pull/11042)).

Non-goals: proving UniFFI-era `moq-ffi`, proving retiring `rs/libmoq`, duplicating proofs for `rust2-ffi`'s generated C callback-once delivery or opaque handle-table ABA safety (tracked upstream in [kixel-ai/rust2#1540](https://github.com/kixel-ai/rust2/issues/1540)), or adding standalone `.tla` specs.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on verification and coverage gaps):

- ✅ Gate FFI lifecycle proofs on `ffi-exporter` by placing this quest in `0.24.0` (which stays parked until `resplit-milestones` moves `ffi-exporter` into `0.23.0` and wires `0.24.0/README.md` to require `0.23.0/README.md`), so proofs target the shrunk `rust2-ffi` facade rather than UniFFI-era `moq-ffi` code (rejected: running proofs on UniFFI-era `moq-ffi` in `0.22.x-later` and rewriting them after `ffi-exporter`).

Implementation guidance:

- Extract pure state transitions for `moq-ffi`'s facade consumer/producer lifecycle (creation, active reads, cancel, drop, and shutdown) and verify with `klaw` and `klaw::live` in `cargo nextest`:
  - `CancelReleasesDemand`: cancelling or dropping any facade consumer or subscription handle in any reachable state releases upstream `moq-net` demand without leaking active registrations.
  - Include a negative-control mutant reproducing [moq-dev/moq#11042](https://github.com/moq-dev/moq/pull/11042) (cancelled consumer keeping demand alive) proving the model catches it.
- Add bounded `#[cfg(kani)]` harnesses in `moq-ffi` covering its own boundary conversions (durations, slices, length/error bounds), and register `moq-ffi` in both `rs/justfile`'s `kani` recipe (its `crates` list and `prove` case) and `.github/workflows/suite-kani.yml`'s `matrix.crate` list so Nightly proves it in its own job.
- Generated C callback-once delivery (`bool cancelled`, `user_data` cleanup) and generated handle-table ABA safety belong to `rust2-ffi`'s exporter and runtime, tracked upstream in [kixel-ai/rust2#1540](https://github.com/kixel-ai/rust2/issues/1540).
- Keep the `klaw` tests fast enough for `just ci` and the Kani harnesses within Nightly's `kani` budget.

Public API: none. Wire: none.

## Related

- [Switch moq's bindings to rust2's exporter](/quest/0.23/ffi-exporter.md) - prerequisite breaking switch (sorts into `0.23`, ahead of `0.24`; `0.24/README.md` gates behind `0.23/README.md`)
- [kixel-ai/rust2#1540](https://github.com/kixel-ai/rust2/issues/1540) - upstream `klaw`/Kani proofs for `rust2-ffi`'s generated callback-once delivery and handle-table ABA safety
- [Prune redundant moq-ffi and binding tests to focus on FFI boundary contracts](/quest/0.24/prune-ffi-binding-tests.md) - trims duplicated protocol tests once FFI lifecycle contracts are covered
