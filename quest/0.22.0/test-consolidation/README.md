# Consolidate brittle, white-box, and redundant test suites

## Goal

Cut ~290k+ net-new LoC of brittle implementation-coupled, white-box, mock-heavy, and duplicated tests across Rust crates and staying Phase-2 JS packages (plus immediate pre-`rust2-wasm` relief in `js/net`) by replacing single-case unit-test piles with behavioral, property, differential, and model-based suites while keeping all `klaw` models, Kani/Verus/Agda proofs, fuzzers, and cross-language interop contracts intact.

Non-goals: using `cargo-mutants` (deleted per 2026-12-24 maintainer decision), weakening formal models/proofs/fuzzers/interop, duplicating [prune-tests/moq-net.md](/quest/0.24/prune-tests/moq-net.md) (`model/`+`lite/`), [prune-tests-moq-mux-ts.md](/quest/0.24/prune-tests-moq-mux-ts.md), [prune-ffi-binding-tests.md](/quest/0.24/prune-ffi-binding-tests.md), or [rust2-wasm](/quest/0.23/rust2-wasm/README.md), or changing public APIs or wire semantics.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` test & CI pruning audit):

- ✅ **Delete `cargo-mutants` entirely**: consolidate directly onto behavioral, property, differential, and formal/model suites without running mutation-kill campaigns or chasing per-helper line coverage (rejected: keeping `cargo-mutants` for `moq-net` or `ietf/`).
- ✅ Plan the full wave across `moq-net` integration/`ietf/`, `kuic`, `kongest`, `libmoq`, `moq-relay`, `moq-tokio`/`moq-uring`, `js/{watch,publish,signals}`, `js/net` pre-cutover, and the 9 `klaw`/Kani/Agda-backed crates (rejected: deferring the 9-crate wave or deferring `js/{watch,publish,signals}`).

Each child PR runs independently in parallel, preserves mocked time (`AGENTS.md`), and follows two mandatory guardrails before deleting any test or module:

- **Preserve every formal model and proof**: keep every `klaw` model, Kani proof, Verus proof, Agda proof, and any `mod model;` / `mod invariants;` / `mod history;` declaration or helper module they import (including declarations nested inside a pruned `#[cfg(test)] mod tests` block).
- **Preserve cross-referenced tests and simulators**: keep any test, benchmark, or simulator named by another file (a skill, quest, doc, script, or `Mirrors the Rust` comment; verify with `rg` before deleting).

Report before/after test LoC, test count, test runtime/slot time, and production line coverage (`just rs coverage` or `just js coverage`) in `## Validation` without enforcing arbitrary LOC percentage gates.

## Related

- [Trim redundant and over-scheduled CI](/quest/0.22.0/ci-trim/README.md) - sibling CI cost & tooling meta-test epic
- [Prune and consolidate redundant unit tests](/quest/0.24/prune-tests/README.md) - prior pruning epic (`model/`+`lite/` in `moq-net`)
- [Prune and consolidate rs/moq-mux and test/ts suites](/quest/0.24/prune-tests-moq-mux-ts.md) - gated on `kodecs-mpegts`
- [Prune redundant moq-ffi and binding tests](/quest/0.24/prune-ffi-binding-tests.md) - gated on `ffi-exporter`
