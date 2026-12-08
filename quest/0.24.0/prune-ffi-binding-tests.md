# [M] Prune redundant moq-ffi and binding tests to focus on FFI boundary contracts

## Goal

Cut redundant core-protocol re-testing across `rs/moq-ffi` (12.2k test lines pre-exporter) and the language wrappers (`py/`, `go/`, `kt/`, `swift/`, `dart/`, `cpp/moq/`, ~20k test lines) after `ffi-exporter` lands, consolidating them onto FFI boundary contracts (type marshalling, error mapping, cancellation/drop/finalizer cleanup, thread safety, and one real-network interop smoke path per binding) instead of re-verifying `moq-net` semantics or chasing line coverage.

Non-goals: weakening `test/interop`, removing `c/moq` or `cpp/moq` sanitizer probes, or deleting FFI cancellation and lifecycle regression tests.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on verification and coverage gaps):

- ✅ Gate FFI and binding test pruning on `ffi-exporter` in `0.24.0` (which sequences behind `0.23.0` where `ffi-exporter` moves via `resplit-milestones`), so pruning runs once on the post-exporter `moq-ffi` facade and regenerated wrappers instead of twice (rejected: pruning UniFFI-era `moq-ffi` tests in `0.22.x-later`).

Implementation guidance (following `/quest/m4/prune-tests/README.md` guardrails):

- Audit `rs/moq-ffi` tests once `ffi-exporter` shrinks the facade: delete unit tests that duplicate `moq-net` track, resume, cache, or routing semantics already proved in `moq-net` and consolidate remaining FFI API tests into table-driven suites.
- Audit `py/`, `go/`, `kt/`, `swift/`, `dart/`, and `cpp/moq/` wrapper tests: keep marshalling, error-mapping, cancellation/GC/finalizer cleanup, concurrency, and doc-sample tests; remove duplicated protocol-logic matrices that belong in `moq-net` or `test/interop`.
- Report before/after test LOC and wrapper test wall time in `## Validation`, and confirm `just test interop --all` stays green.

Public API: none. Wire: none.

## Related

- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter.md) - prerequisite breaking switch (sorts into `0.23.0`, ahead of `0.24.0`; `0.24.0/README.md` gates behind `0.23.0/README.md` once `resplit-milestones` lands)
- [Prune and consolidate redundant unit tests](/quest/m4/prune-tests/README.md) - sibling pruning epic and guardrails
- [Prove post-exporter moq-ffi handle, cancellation, and demand-release invariants with kla and Kani](/quest/0.24.0/ffi-lifecycle-proofs.md) - formal coverage of FFI lifecycle contracts
