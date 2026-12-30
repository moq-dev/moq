# [M] Prove moq-ffi cancellation and demand-release invariants with klaw and Kani

## Goal

Exhaustively check `moq-ffi`'s facade lifecycle with `klaw` and `klaw::live` in `cargo nextest` and prove `moq-ffi`'s own boundary conversions (durations, buffer slices, length bounds) with Kani (`just rs kani moq-ffi`, its own Nightly matrix job), proving that cancelling or dropping any facade consumer or subscription handle in any reachable state releases upstream `moq-net` demand without leaking registrations (preventing regressions like [moq-dev/moq#11042](https://github.com/moq-dev/moq/pull/11042)).

Non-goals: proving retiring `rs/libmoq`, duplicating proofs for UniFFI's or a future generator's generated callback-delivery / handle-table runtime, or adding standalone `.tla` specs.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782), superseding the 2026-12-07 `ffi-exporter` gate):

- ✅ Retire `quest/0.23/ffi-exporter.md` and rebase UniFFI-compatible FFI proofs onto current `rs/moq-ffi` so `moq-ffi`'s lifecycle and boundary conversions are proved on the supported UniFFI stack without blocking on `kixel-ai/rattle2` `snek ffi` v2 (rejected: blocking every dependent FFI quest on `snek ffi` v2; keeping `rust2`'s `ffi-exporter`).

Implementation guidance:

- Extract pure state transitions for `moq-ffi`'s facade consumer/producer lifecycle (creation, active reads, cancel, drop, and shutdown) and verify with `klaw` and `klaw::live` in `cargo nextest`:
  - `CancelReleasesDemand`: cancelling or dropping any facade consumer or subscription handle in any reachable state releases upstream `moq-net` demand without leaking active registrations.
  - Include a negative-control mutant reproducing [moq-dev/moq#11042](https://github.com/moq-dev/moq/pull/11042) (cancelled consumer keeping demand alive) proving the model catches it.
- Add bounded `#[cfg(kani)]` harnesses in `moq-ffi` covering its own boundary conversions (durations, slices, length/error bounds), and register `moq-ffi` in `rs/manual.just`'s `kani` recipe (its `crates` list and `prove` case), `sh/dispatch.d/proofs.sh`, `quest.toml`, and `.github/workflows/suite-kani.yml`'s `matrix.crate` list so `just ci` proves it when a diff reaches it and Weekly proves it in its own job.
- Keep the `klaw` tests fast enough for `just ci` and the Kani harnesses within Nightly's `kani` budget.

Public API: none. Wire: none.

## Related

- [Prune redundant moq-ffi and binding tests to focus on FFI boundary contracts](/quest/0.24/prune-ffi-binding-tests.md) - trims duplicated protocol tests once FFI lifecycle contracts are covered
