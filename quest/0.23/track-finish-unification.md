# [S] Unify track::Producer::finish and finish_at across moq-net and @moq/net

## Goal

Unify `track::Producer::finish` and `finish_at` across `rs/moq-net` and `js/net` (`@moq/net`): today Rust's `finish(self) -> Result<Finished>` consumes `self` while `finish_at(&mut self, end: Position) -> Result<()>` borrows `&mut self` (despite interior mutability) and returns a different type, forcing callers to know two asymmetric signatures for declaring track end.

Non-goals: parameterizing `model/meta.rs` over a `track::Mode` generic (explicitly dropped on 2026-12-28 to avoid leaking generic type parameters into rustdoc, trait bounds, and caller signatures for a small 301-LOC wrapper module), converting `group::Producer::create_frame` to borrow `&mut group::Producer`, or duplicating [group-finish-end](/quest/0.23/group-finish-end.md).

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ graduate `track::Producer::finish` / `finish_at` unification into a settled `0.23.0` implementation quest (mirrored in `js/net` per `AGENTS.md` Cross-Package Sync) and **drop** the `Mode` generic half of `track-finish-and-meta-mode-spike` (rejected: adding a `Mode` type parameter to `track::Consumer`/`Subscriber`/`group::Consumer`; running a throwaway spike).

Steps:

1. **Unify `track::Producer::finish` / `finish_at` (`rs/moq-net/src/model/track/producer.rs`)**:
   - Inspect all workspace callers of `finish` and `finish_at` (including wire drivers that declare an ahead-of-edge end while continuing to write groups below it).
   - Unify into one consistent receiver/return shape (e.g., `finish(self, end: impl Into<Option<Position>>) -> Result<Finished>` where `Finished` allows writing groups below `end`, or consistent `&self` `finish_at(end: Position)` + `finish(self)` if wire drivers require retaining `Producer` mutably; pick the cleanest shape without fighting `lite`/`ietf` drivers).
2. **Mirror in `js/net` (`js/net/src/track.ts`, `js/net/api/index.api.md`)**:
   - Mirror the unified `Track.Producer.finish(...)` signature in `@moq/net` and update `js/net/api/index.api.md` via `just js fix`.
3. **Migrate callers and verify**:
   - Update `rs/` and `js/` callers and `moq-ffi` (plus active wrappers `py/`, `cpp/`, `c/` if `finish` is exposed).
   - Mark the PR title with `!`, document the migration under `## Impact` for `MIGRATE.md`, and run `just check` (and `just test interop --all` if `moq-ffi` changes).

Public API: breaking in `moq-net` and `@moq/net` (unified `track::Producer::finish` / `Track.Producer.finish`). Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - cuts `rs/moq-net` onto the redesigned Rattle core so track-finish unification is not implemented twice
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - cuts `js/net` onto the redesigned engine before unifying `Track.Producer.finish`

## Related

- [Require an explicit group end on finish and make dropping a group keep its frames](/quest/0.23/group-finish-end.md) - sibling `0.23` group termination cleanup
