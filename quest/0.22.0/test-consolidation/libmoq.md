# [M] Prune protocol re-testing from rs/libmoq/src/test.rs to focus on C ABI contracts

## Goal

Cut ~8.8k LoC (~76% of `rs/libmoq/src/test.rs`'s 11,510 LoC, 191 tests) by deleting the ~128 verbose `unsafe { moq_* }` tests that re-verify `moq-net`, `hang`, `moq-json`, `moq-audio`, and `moq-video` semantics already tested in those crates, keeping only C ABI boundary contract tests (~2.5k LoC) plus the real C link suite (`just rs c-tests`).

Non-goals: weakening `rs/libmoq/tests/*.c` (`just rs c-tests`), header `parity` checks, or C ABI null/handle/error/callback safety guarantees; duplicating [prune-ffi-binding-tests](/quest/0.24/prune-ffi-binding-tests.md) (which covers `moq-ffi` and UniFFI wrappers, not `libmoq`).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ prune `rs/libmoq/src/test.rs` down to C ABI contracts directly without `cargo-mutants`.

Approach:

1. **Keep C ABI boundary contracts** (~2.5k LoC in `rs/libmoq/src/test.rs` + `src/error.rs` + `parity`):
   - Null pointer / zero-length / invalid UTF-8 / embedded NUL rejections.
   - Invalid handle, double-close, and cross-kind handle non-interchangeability.
   - Thread-local `moq_error()` and `moq_error_protocol()` set before callbacks fire.
   - Callback lifecycle (no snapshot after terminal `CLOSED`, drop/free cleanup, panic/unwind safety).
   - Header `parity` checks and one minimal publish→subscribe smoke per major surface (raw track, media, JSON).
2. **Delete redundant protocol/media scenario re-tests** (~8.8k LoC):
   - Remove the 100–295-line protocol tests duplicating `moq-net`/`moq-json`/`moq-video`/`moq-audio`/`hang` (e.g., `preencoded_rungs_and_rate_control` at `:10943`, `publish_catalog_roundtrip` at `:1311`, `json_window_refreshes_a_bounded_checkpoint` at `:4115`, `raw_track_reads_past_a_group_a_drop_left_open` at `:10150`, and the real `std::thread::sleep(10ms)` test at `:9517`).
3. **Validation**: run `just ci` and `just rs c-tests`, reporting before/after test LoC, test count, runtime, and coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Prune redundant moq-ffi and binding tests](/quest/0.24/prune-ffi-binding-tests.md) - sibling FFI boundary pruning quest
