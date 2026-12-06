# [S] Keep proof-only edits from rebuilding Rust dependents in the merge queue

## Goal

`sh/rs/select.sh` stops treating non-Rust proof/doc paths under `rs/<crate>/` (such as `verify/`, `README.md`, `MIGRATE.md`) as library changes that rebuild all reverse dependents and `rs_cross`, while `sh/rs/reads.sh` catches intra-crate `CARGO_MANIFEST_DIR` reads (such as `rs/moq-net/src/route/tests/algebra.rs` reading `verify/route-algebra`) so no test that reads proof vectors is ever under-selected.

Non-goals: weakening selection for real Rust source or build-script inputs.

## Plan

Tracked in [moq-dev/moq#10253](https://github.com/moq-dev/moq/issues/10253).

Today `sh/rs/select.sh` seeds `rs/([^/]*)/.*` (everything except `benches|tests|examples`) as a library change, causing proof-only edits under `rs/moq-net/verify/` to run 21 min / 12,250 tests across dependents. Meanwhile `sh/rs/reads.sh` only scans `../` climbs outside the crate, so it does not currently emit intra-crate `CARGO_MANIFEST_DIR/verify/route-algebra`.

Steps:
- Extend `sh/rs/reads.sh` (or explicit target-input tracking) to capture intra-crate `CARGO_MANIFEST_DIR` file/dir reads such as `verify/route-algebra` in `algebra.rs`.
- Exclude non-build proof/doc paths under `rs/<crate>/` from `select.sh`'s library-change seed unless matched as a test/target input.
- Add cases to `sh/rs/select.test.py` proving both: (a) a pure TLA+ edit under `rs/moq-net/verify/` skips reverse dependents and `rs_cross`, and (b) editing `rs/moq-net/verify/route-algebra/...` still selects `moq-net`'s `algebra` test.

Public API: none. Wire: none.

## Related

- [Fix rs/select skipped tests](/quest/m3/rs-select-skipped-tests.md) - also edits `sh/rs/select.sh` and `sh/rs/select.test.py`

## Closes

- [#10253](https://github.com/moq-dev/moq/issues/10253)
