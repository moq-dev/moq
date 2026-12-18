# [M] Extend moq-hls export kla models to open-segment LL-HLS parts

## Goal

Extend `moq-hls`'s `grid` and `segments` `kla` models to cover open-segment LL-HLS byte-range parts (`Grid::opened`, `serves_open`, and `Opened::Cut`), proving cross-edge agreement on open-segment parts and tag/byte stability before and after listing or resize cuts once PR #12359 lands.

Non-goals: loosening existing `grid` or `segments` invariants, modeling CMAF byte layout, or adding standalone `.tla` specs.

## Plan

Context: the base `kla` models in `rs/moq-hls/src/export/{grid,segments}/model.rs` (added by [moq-dev/moq#12359](https://github.com/moq-dev/moq/pull/12359)) were written against `grid::RULES` 5 before LL-HLS byte-range parts ([moq-dev/moq#12202](https://github.com/moq-dev/moq/pull/12202)) landed.

Steps:
- Extend `rs/moq-hls/src/export/grid/model.rs` to model `Grid::opened`, the open segment's groups, and its `whole` flag across edges (including parts cut by `part_step`), proving multi-edge agreement on open-segment parts alongside existing whole-segment invariants.
- Extend `rs/moq-hls/src/export/segments/model.rs` to model `segments::State::open`, `serves_open`, and `Opened::Cut` rows (`Row::original`), proving that a segment's parts stay servable under the tag it opened with after a resize cuts it short, and that a part served before listing is never served under a different tag or with different bytes once the segment is listed or cut.
- Keep all existing invariants intact and add witness (`find`) or negative-control checks proving each new rule catches broken variants.
- Fix small non-breaking root causes inline; file reproducible fix quests/issues for larger counterexamples. Keep runtime fast enough for `cargo nextest` in `just ci`.

Public API: none. Wire: none.

## Required

- [Prove moq-hls export grid, segment window, and driver invariants with kla](/quest/0.22.x/kla-non-core/hls-export.md) - adds the base `grid` and `segments` `kla` models ([moq-dev/moq#12359](https://github.com/moq-dev/moq/pull/12359))

## Closes

- [#12431](https://github.com/moq-dev/moq/issues/12431)
