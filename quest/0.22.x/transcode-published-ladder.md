# [S] Expose published rung state and retirement edges on moq_transcode::active

## Goal

`moq_transcode::Transcoder::active()` reports which transcoded rungs are currently published in the derivative catalog (including retirement edges when a rung leaves the catalog) via `active::Update` and `active::Rendition`, without creating subscriber demand or dropping billing counters for retired rungs that encoded.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10939](https://github.com/moq-dev/moq/issues/10939)):
- ✅ Extend `active::Update` (`#[non_exhaustive]`) and `active::Rendition` with `published: bool` and emit retirement updates when a rung is removed from the published derivative catalog, keeping one cursor (`Transcoder::active()`) for callers observing both live rungs and billing counters (rejected: separate `Transcoder::published(&self)` watch; exposing a passive `hang::Catalog` watch on `Transcoder`).

Implementation guidance:
- Currently `rs/moq-transcode/src/active.rs:54-62,252-260,432-435` keeps retired rungs with `refs > 0 || frames() > 0` in `state.ladder` indefinitely (for billing counters) and silently prunes unused rungs (`state.pruned += 1`) without emitting an update, so callers cannot tell which rungs are currently published without subscribing to `output`'s catalog track (which adds subscriber demand).
- Because `active::Update` is already `#[non_exhaustive]`:
  - Add `pub published: bool` to `active::Update` and `pub fn published(&self) -> bool` to `active::Rendition` (strictly additive, patch-safe for `0.22.x-later`).
  - When `active::Producer::retire` retires a rung from the published catalog (whether or not it ever encoded), flip its `published` state to `false` and deliver a retirement edge (`published: false`) to any `active::Consumer` that previously saw it as published, while still keeping `refs > 0 || frames() > 0` handles readable for billing and pruning unused handles once no cursor needs them (or bounding state across repeated source resizes).
  - Update `active.rs`'s existing unit test (`pruning is not an edge` at line 663) and doc comments to reflect the new retirement edge semantics, and add tests covering source-resize retirement of both idle and previously-encoded rungs without adding demand to `output`.

Public API: additive (`active::Update::published` field on `#[non_exhaustive]` struct and `active::Rendition::published(&self) -> bool` in `moq-transcode`). Wire: none.

## Closes

- [#10939](https://github.com/moq-dev/moq/issues/10939)
