# [S] Pass optional end timestamp when finishing data tracks in moq-ffi and libmoq

## Goal

Expose an additive way for JSON data-track producers in `rs/moq-ffi` (`rs/moq-ffi/src/json.rs`), `rs/libmoq` (`rs/libmoq/src/publish.rs`), and all active language wrappers (`py/`, `cpp/`, `c/`) to pass an optional `end` timestamp to `moq_mux::json::{Snapshot,Stream}::finish(end)` (landed by [catalog-finished-tracks.md](/quest/0.23/catalog-finished-tracks.md)) so finished data tracks stay listed in the catalog with their `start` and `end` instead of vanishing immediately.

Non-goals: breaking existing `finish()` signatures in `0.23.x` (`version.json` `phase = "additive"`, `just api-diff --deny` passes), or changing parked finished-producer retention lifetime (tracked separately in [ffi-finished-track-retention.md](/quest/0.23.x/ffi-finished-track-retention.md)).

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan` 24h repository audit of [#15018](https://github.com/moq-dev/moq/issues/15018)): ✅ triage `#15018` as a `[S]` additive quest in `0.23.x` following [catalog-finished-tracks.md](/quest/0.23/catalog-finished-tracks.md).

Steps:

1. **Rust FFI & C core (`rs/moq-ffi/src/json.rs`, `rs/libmoq/src/publish.rs`, `rs/libmoq/src/api.rs`):**
   - Add an additive `finish_at(end: MoqTimestamp)` (taking `MoqTimestamp`, value plus timescale matching sibling `update` / `append` / `push` calls in `rs/moq-ffi/src/json.rs:301,491,699`, or an optional `Option<MoqTimestamp>` default where the wrapper language supports it compatibly while preserving existing `finish()` under `phase = "additive"`) on the JSON snapshot/stream producers that converts `end` and forwards `Some(end)` to `moq_mux::json::{Snapshot,Stream}::finish(end)`.
   - Add the corresponding additive C functions in `rs/libmoq/src/api.rs` / `rs/libmoq/src/publish.rs` taking `end: *const moq_timestamp` (matching `moq_publish_json_*` timestamp arguments and `ffi::parse_timestamp` in `rs/libmoq/src/ffi.rs:673`, keeping existing `moq_publish_json_*_finish` C signatures intact).
2. **Active wrappers (`py/`, `cpp/`, `c/`):**
   - Mirror the additive API across `py/moq-rs/`, `cpp/moq/`, and regenerated `c/moq/` (and keep frozen `go/`, `kt/`, `swift/` compiling cleanly per `AGENTS.md`).
3. **Tests & verification:**
   - Add tests in `rs/moq-ffi`, `rs/libmoq`, Python, C++, and C verifying that finishing a JSON data track with an explicit `end` keeps its catalog entry listed with `start` and `end`, while finishing without `end` preserves prior behavior.
   - Run `just api-diff --deny`, `just check`, `just test interop --all`, and `just ci`.

Public API: additive across `moq-ffi`, `libmoq`, `py/`, `cpp/`, and `c/`. Wire: none.

## Closes

- [#15018](https://github.com/moq-dev/moq/issues/15018)

## Related

- [A finished track stays in the hang catalog with its start and end](/quest/0.23/catalog-finished-tracks.md) - introduces `moq_mux::json::{Snapshot,Stream}::finish(end)` in `0.23`
- [Let finished tracks follow the catalog history cutoff in moq-ffi and libmoq](/quest/0.23.x/ffi-finished-track-retention.md) - companion binding retention-cutoff quest
