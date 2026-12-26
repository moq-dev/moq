# [M] Spike: Unify track::Producer::finish / finish_at and parameterize model/meta.rs over track::Mode

## Goal

Implement as a spike in `0.23` and evaluate after implementation whether two focused cleanups in `rs/moq-net/src/model/` reduce surface duplication and silent drift:

1. **Unify `track::Producer::finish` and `finish_at`**: today `finish(self) -> Result<Finished>` consumes `self` while `finish_at(&mut self, end: Position) -> Result<()>` borrows `&mut self` (even though `state` uses interior mutability) and returns a different type, forcing callers to know two asymmetric signatures for declaring track end. Unify their receiver/return shape cleanly (evaluating e.g. `finish(self, end: impl Into<Option<Position>>) -> Result<Finished>` vs `&self` `finish_at`).
2. **Eliminate the drifting 301-LOC `model/meta.rs` mirror**: replace the hand-maintained wrapper structs in `rs/moq-net/src/model/meta.rs` (`meta::{Consumer, Subscribing, Subscriber, Group}`) that duplicate `track::*` and `group::Consumer` methods one-by-one with a `Mode`-parameterized generic (e.g., `track::Consumer<M = Payload>` / `track::Subscriber<M = Payload>` / `group::Consumer<M = Payload>` with `meta::*` as thin type aliases or `Mode::Headers`), so new methods and fixes on `track`/`group` can never silently drift out of `meta`.

Note: `group::Producer::create_frame` intentionally stays **owned** (consuming `group::Producer` and returning `group::Producer` from `frame::Producer::finish`) because poll state machines (`lite::subscriber`, `ietf::subscriber`, `moq-mux::container::Producer`, `fmp4::Import`) store `frame::Producer` inside structs across `.poll()` yields, where a borrowed `frame::Producer<'_>` cannot live alongside `group::Producer` in safe Rust.

Because this is an **API-shape spike**, build the full change in a draft PR, inspect the real before/after diff, rustdoc clarity, and error messages, and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge).

Non-goals: converting `frame::Producer` to borrow `&mut group::Producer`, duplicating [group-finish-end](/quest/0.23/group-finish-end.md) (`group::Producer::finish(end)` and `Drop`), or rewriting `js/net/src/meta.ts` (which already wraps `track.Consumer` directly without Rust's 301-LOC trait mirror).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Keep `group::Producer::create_frame` owned (verified that poll state machines store `frame::Producer` across yields, making `&mut` borrowing impossible in safe Rust) and spike unifying `track::Producer::finish` / `finish_at` plus parameterizing `model/meta.rs` over a `track::Mode` marker in `0.23` (rejected: converting `create_frame` to `&mut` borrow; adding a sync closure helper; dropping the cleanup).
- ✅ Treat this API shape as a spike and evaluate after implementation whether the generic `Mode` parameter and unified `finish` are genuinely cleaner in real callers and rustdoc than the current split.

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/rust2-wasm/`, keep `js/net` hand-written until a measured `rattle2` replacement exists, and restore `js/net` cross-package parity where a counterpart exists (rejected: replacing all JS protocol packages with `snek js` now; deferring changes until `rattle2`'s WasmGC spike reports). If the unified `track::Producer::finish` / `finish_at` signature is kept, mirror it on `js/net`'s `Track.Producer` (`js/net/src/track.ts`, `js/net/api/index.api.md`) per `AGENTS.md` Cross-Package Sync (`model/meta.rs` is a Rust-only internal mirror).

Steps:

1. **Unify `track::Producer::finish` / `finish_at` (`rs/moq-net/src/model/track/producer.rs`)**:
   - Inspect all workspace callers of `finish` and `finish_at` (including `moq-net` wire drivers that declare an ahead-of-edge end while continuing to write groups below it).
   - Prototype the cleanest unified shape (e.g., `finish(self) -> Result<Finished>` + `finish_at(&self, end: Position) -> Result<()>` or `finish(self, end: impl Into<Option<Position>>)` where `Finished` still permits writing groups below `end`) and verify whether `Finished` + `finish_at` collapse cleanly without fighting `lite`/`ietf` subscriber drivers.
2. **Parameterize `model/meta.rs` over `Mode` (`rs/moq-net/src/model/{meta.rs, track/, group.rs}`)**:
   - Introduce a sealed `Mode` marker trait (`Payload` default, `Headers`/`Meta`) on `track::{Consumer<M = Payload>, Subscribing<M = Payload>, Subscriber<M = Payload>}` and `group::Consumer<M = Payload>`, keeping payload-only read methods on `impl<...>` for `Payload` and header-only methods shared across both modes.
   - Re-export `meta::{Consumer, Subscribing, Subscriber, Group}` as type aliases (or verify whether direct aliases keep zero downstream churn for `moq-net` callers that name `meta::*`), deleting the 301-LOC hand-written forwarding mirror.
3. **Migrate callers and verify** with `just check` across the Rust and JS workspaces (mirroring any kept `Track.Producer.finish` / `finishAt` API change in `js/net/src/track.ts` and `js/net/api/index.api.md`, and running `just test interop --all` if `moq-ffi` touches `finish`/`finish_at`).
4. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: net LOC delta, before/after caller diffs, rustdoc readability and compiler-error quality of the `Mode` generic (check whether default type parameter `M = Payload` stays invisible to normal callers or leaks into trait bounds/signatures), and a per-piece recommendation (unifying `finish` vs `Mode`-parameterized `meta.rs`).
   - Add a `Maintainer:` decision under PR `## Waiting` (keep all / keep a subset / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: breaking in `moq-net` (`track::Producer::finish`/`finish_at` and `meta`/generic `Mode` types; spike in `0.23`, evaluated by maintainer before merging or closing). Wire: none.

## Related

- [Require an explicit group end on finish and make dropping a group keep its frames](/quest/0.23/group-finish-end.md) - sibling `0.23` group termination cleanup
