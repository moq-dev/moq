# [M] Prune redundant moq-ffi and binding tests to focus on FFI boundary contracts

## Goal

Cut redundant core-protocol re-testing across UniFFI `rs/moq-ffi` (12.2k test lines) and the retained language wrappers (`py/`, `go/`, `kt/`, `swift/`, `cpp/moq/`, ~20k test lines), consolidating them onto FFI boundary contracts (type marshalling, error mapping, cancellation/drop/finalizer cleanup, thread safety, and one real-network interop smoke path per binding) instead of re-verifying `moq-net` semantics or chasing line coverage.

Non-goals: weakening `test/interop`, removing `c/moq` or `cpp/moq` sanitizer probes, or deleting FFI cancellation and lifecycle regression tests.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782), superseding the 2026-12-07 `ffi-exporter` gate):

- ✅ Retire `quest/0.23/ffi-exporter.md` and rebase FFI and binding test pruning onto the supported UniFFI `rs/moq-ffi` crate and retained wrappers rather than waiting for `kixel-ai/rattle2` `snek ffi` v2 (rejected: blocking every dependent FFI quest on `snek ffi` v2; keeping `rust2`'s `ffi-exporter`).

Implementation guidance (following `/quest/0.24/prune-tests/README.md` guardrails):

- Audit `rs/moq-ffi` tests: delete unit tests that duplicate `moq-net` track, resume, cache, or routing semantics already proved in `moq-net` and consolidate remaining FFI API tests into table-driven suites.
- Audit `py/`, `go/`, `kt/`, `swift/`, and `cpp/moq/` wrapper tests: keep marshalling, error-mapping, cancellation/GC/finalizer cleanup, concurrency, and doc-sample tests; remove duplicated protocol-logic matrices that belong in `moq-net` or `test/interop`.
- Report before/after test LOC and wrapper test wall time in `## Validation`, and confirm `just test interop --all` stays green.

Public API: none. Wire: none.

## Related

- [Prune and consolidate redundant unit tests](/quest/0.24/prune-tests/README.md) - sibling pruning epic and guardrails
- [Prove moq-ffi cancellation and demand-release invariants with klaw and Kani](/quest/0.24/ffi-lifecycle-proofs.md) - formal coverage of FFI lifecycle contracts
