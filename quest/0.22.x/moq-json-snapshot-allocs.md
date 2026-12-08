# [S] Avoid double serialization and DOM re-parse on moq-json snapshot rollovers

## Goal

`moq-json`'s snapshot encoder reuses its already-serialized scratch buffer, pre-sizes snapshot allocations from the prior snapshot length, and applies the already-computed patch in place to its parsed baseline on `MAX_DELTA_FRAMES` and `max_group_bytes` rollovers, eliminating double `T::Serialize` visits and the 55.5 MiB DOM rebuild spike on large `moq-stats` tables.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10956](https://github.com/moq-dev/moq/issues/10956)):
- ✅ Plan in `0.22.x-later` scoped to scratch reuse, allocation pre-sizing, and in-place patch application on `MAX_DELTA_FRAMES` / `max_group_bytes` rollovers (leaving explicit `reset()` and `null`-forced snapshots simple rather than building a custom DOM updater) (rejected: closing; over-engineering `reset()`/`null` DOM avoidance).

Implementation guidance:
- **Eliminate double serialization (`rs/moq-json/src/snapshot/encoder.rs:426-451`)**: When `!self.resync` and `Baseline::Parsed(last)`, line 426 serializes `value` into `self.scratch.get_mut().next_buffer()` via `strict::to_writer`, diffs it, and then on `forced_snapshot || !self.delta_allowed()` or `group_bytes + charge > max_group_bytes` calls `self.encode_snapshot(value)` which calls `strict::to_vec(value, 0)?` a second time (violating `encoder.rs:328-330`'s single-visit `T::Serialize` invariant). Reuse the already-serialized bytes from scratch instead of re-serializing `value`.
- **Apply already-computed patch in place on rollover (`encoder.rs:341-342,427`)**: On `MAX_DELTA_FRAMES` (256) and `max_group_bytes` rollovers, `patch` was already computed against `last`; apply it in place via `apply_generated_bytes` instead of calling `serde_json::from_slice(&snapshot)?` (which currently triggers ~520k allocs and a 55.5 MiB spike on a 20k-row `moq-stats` table).
- **Pre-size snapshot `Vec` (`rs/moq-json/src/strict.rs:47`)**: Pass a capacity hint (seeded from the prior snapshot length) instead of hardcoded `Vec::with_capacity(128)` to avoid ~16 doubling reallocs on multi-MB snapshots.
- Add a unit test asserting `T::Serialize` is visited exactly once on `MAX_DELTA_FRAMES`, `max_group_bytes`, and `null`-forced snapshot transitions, and verify before/after allocations on `rs/moq-json/benches/table.rs` (adding a rollover benchmark if needed since `forced-snapshots` calls `reset()` before `update()`).

Public API: none (internal to `moq-json`). Wire: none.

## Closes

- [#10956](https://github.com/moq-dev/moq/issues/10956)
