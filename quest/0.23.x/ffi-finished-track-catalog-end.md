# [S] Pass optional end timestamp when finishing data tracks in moq-ffi

## Goal

Expose an additive way for JSON data-track producers in `rs/moq-ffi` (`rs/moq-ffi/src/json.rs`) and all active language wrappers (`py/`, `cpp/`, `c/`) to pass an optional `end` timestamp to `moq_mux::json::{Snapshot,Stream}::finish(end)` (landed by catalog-finished-tracks.md) so finished data tracks stay listed in the catalog with their `start` and `end` instead of vanishing immediately.

Non-goals: breaking existing `finish()` signatures in `0.23.x` (`version.json` `phase = "additive"`, `just api-diff --deny` passes), adding new C functions to frozen `rs/libmoq` (which stays bug-fix-only on `0.22` per [c-retire.md](/quest/parked/c-retire.md)), or changing parked finished-producer retention lifetime (see [#15044](https://github.com/moq-dev/moq/pull/15044)).

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan` 24h repository audit of [#15018](https://github.com/moq-dev/moq/issues/15018)): ✅ triage `#15018` as a `[S]` additive quest in `0.23.x` following catalog-finished-tracks.md.

Updated 2026-12-31 (maintainer, `/quest-plan` `0.23` audit): ✅ honor [c-retire.md](/quest/parked/c-retire.md)'s `0.22` bug-fix-only freeze on `rs/libmoq` and scope `#15018` to `rs/moq-ffi` + active wrappers (`py/`, `cpp/`, `c/`) with no new `rs/libmoq` C functions (rejected: adding new `libmoq` C functions and bumping `libmoq` to `0.23`).

Steps:

1. **Rust FFI (`rs/moq-ffi/src/json.rs`):**
   - Add an additive `finish_at(end: MoqTimestamp)` (taking `MoqTimestamp`, value plus timescale matching sibling `update` / `append` / `push` calls in `rs/moq-ffi/src/json.rs:301,491,699`, or an optional `Option<MoqTimestamp>` default where the wrapper language supports it compatibly while preserving existing `finish()` under `phase = "additive"`) on the JSON snapshot/stream producers that converts `end` and forwards `Some(end)` to `moq_mux::json::{Snapshot,Stream}::finish(end)`.
2. **Active wrappers (`py/`, `cpp/`, `c/`):**
   - Mirror the additive API across `py/moq-rs/`, `cpp/moq/`, and regenerated `c/moq/` (and keep frozen `go/`, `kt/`, `swift/` compiling cleanly per `AGENTS.md`).
3. **Tests & verification:**
   - Add tests in `rs/moq-ffi`, Python, C++, and C verifying that finishing a JSON data track with an explicit `end` keeps its catalog entry listed with `start` and `end`, while finishing without `end` preserves prior behavior.
   - Run `just api-diff --deny`, `just check`, `just test interop --all`, and `just ci`.

Public API: additive across `moq-ffi`, `py/`, `cpp/`, and `c/` (no `libmoq` C ABI additions). Wire: none.

## Closes

- [#15018](https://github.com/moq-dev/moq/issues/15018)

## Related

- [#15044](https://github.com/moq-dev/moq/pull/15044) - finished media retention in the bindings
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - keeps `rs/libmoq` frozen on `0.22` bug-fix-only until `moq-c` publishes
