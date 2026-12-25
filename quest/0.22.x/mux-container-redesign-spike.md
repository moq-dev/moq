# [M] Spike: Redesign moq-mux::container lifecycle enums, one-step Consumer::subscribe, Rendition, and ExportSource::new

## Goal

A concrete implementation spike and post-implementation verdict on whether four coordinated API cleanups in `moq-mux::container` materially shrink implementation and caller code and eliminate misuse traps:

1. Collapse `Consumer` (41 fields, 9 bools, 18 `Option`s) and `Producer` (29 fields, 4 bools, 20 `Option`s) into single lifecycle phase enums.
2. Replace the two-step `Playout` + `Consumer::new` setup with one-step `Consumer::subscribe(&track_consumer, wire, delivery)` so subscription and playout state cannot desync.
3. Split `Rendition<C, R>` from raw `Producer<C>` (with a shared `Reconfigurable` trait), making the runtime `NotPublished` trap on `Producer<C, ()>` unrepresentable and removing duplicated `reconfigure` logic.
4. Replace `ExportSource`'s five parallel 4-argument `for_*` constructors with a single `ExportSource::new` taking a `MediaSpec` enum.

This is a **non-merging draft spike** in `0.22.x` (`phase = "additive"`): prototype the full API shape on a draft PR, evaluate whether the real diff is a clear net improvement over `main`, and stop for a maintainer keep/revise/drop verdict before `0.23` opens. Never merge this PR; if approved, file a `0.23` breaking quest carrying the winning shape.

Non-goals: changing wire framing, duplicating [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md) (`Delay` -> `Delivery`), or merging breaking `moq-mux` changes while `version.json` `phase = "additive"`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Run as a non-merging spike in `0.22.x` prototyping all four pieces together (`Consumer`/`Producer` phase enums, one-step `Consumer::subscribe`, `Rendition<C, R>`, `ExportSource::new(MediaSpec)`) so we can evaluate the actual before/after diff before `0.23` opens (rejected: committing to the breaking shape upfront in `0.23`; spiking only `Consumer::subscribe` + phase enums; deferring to `0.24`).
- ✅ Evaluate every proposed API shape after implementation on real code: keep only what proves measurably cleaner, revise what adds friction, and drop what does not earn its breaking cost.

Steps:

1. **Prototype the four shapes in `rs/moq-mux/src/container/`**:
   - `consumer.rs`: replace the split `Option`/bool bag with one lifecycle phase enum (`Joining | Streaming | Draining | Ended`) holding per-phase state; replace two-step `Playout` + `Consumer::new` with one-step `Consumer::subscribe(&track_consumer, wire, delivery)` (composing cleanly with `Delivery` from [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md)).
   - `producer.rs`: replace the split `Option`/bool bag with one lifecycle phase enum (`Idle | SkippingUntilKeyframe | Open | Failed`); split `Rendition<C, R>` (catalog-published rendition) from raw `Producer<C>` (removing `Producer<C, ()>` and runtime `NotPublished`) and unify duplicated `reconfigure` paths behind one shared helper/trait.
   - `source.rs`: collapse the five parallel 4-arg `ExportSource::for_*` constructors into `ExportSource::new` accepting a typed `MediaSpec` enum.
2. **Migrate enough real callers (`moq-mux` tests, `moq-cli`, `moq-gst`, `moq-hls`, `moq-ffi`)** on the draft branch to expose every borrow, `Send`, async poll, and FFI ergonomics trade-off.
3. **Verify**: run `just check` on touched crates (expecting `just api-diff --deny` to flag the intentional spike break; note it as expected for a non-merging draft spike).
4. **Post-implementation evaluation (required before concluding)**:
   - Report in the draft PR summary: net LOC delta (implementation + migrated callers), concrete before/after call-site snippets, which bug classes vanished, and any unexpected borrow/trait/async/FFI friction introduced by each of the 4 pieces individually.
   - Add a `Maintainer:` decision under PR `## Waiting` with an explicit per-piece recommendation (keep all / keep a subset / revise / drop). Never merge this draft PR; if kept, file the follow-up `0.23` quest(s) for the approved pieces and close the spike PR.

Public API: none (non-merging draft spike; if approved, file a `0.23` breaking quest). Wire: none.

## Related

- [Remove wire Min Age, rename subscriber Max Age to Max Delay, and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - coordinates `Delivery` on `Consumer::subscribe`
- [Share export reader plumbing in moq-mux](/quest/0.24/mux-shared-export-reader.md) - sibling `ExportSource` cleanup
