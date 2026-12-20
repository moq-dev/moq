# [M] Prefix-scoped activity snapshots on moq_relay::activity::Handle

## Goal

`moq_relay::activity::Handle` answers prefix-scoped activity queries in time proportional to matching sessions and routes rather than total relay inventory, preserving registration identity, cross-root visibility, scope changes, route withdrawals, disconnects, and the single-revision no-history model without stalling admissions.

Non-goals: incremental change cursors, event history queues, or changing existing `Handle::snapshot()` behavior.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12207](https://github.com/moq-dev/moq/issues/12207)): ✅ add a prefix-scoped snapshot query on `activity::Handle` (rejected: incremental change cursor with event history; closing).

Context from [#12207](https://github.com/moq-dev/moq/issues/12207):
- With 100,000 live in-memory publishers across 1,000 grant roots (100 matching a single root), `Handle::snapshot()` took a median 376 ms (9.7 ms at 10,000 publishers) because it clones weak handles for every session (`rs/moq-relay/src/session/activity.rs:126`) and collects the entire route table (`rs/moq-net/src/model/origin.rs`).

Guidance:

1. **Additive public API (`rs/moq-relay/src/session/activity.rs`)**:
   - Add a prefix-scoped snapshot method on `Handle` (for example `snapshot_prefix(&mut self, prefix: &Path) -> Snapshot`, leaving `snapshot(&mut self)` intact for `0.22.x` patch safety).
   - Preserve `Id` / `RouteId` registration identity, current `Grant` (including in-band scope updates), route withdrawals, disconnects, and cross-root visibility so a reader can still tell when a matching session also spans roots outside the queried prefix (including sessions whose root is an ancestor of `prefix` or whose grants/subscriptions intersect `prefix`).
   - Keep the single-revision no-history model (`Handle::changed()` still wakes on any preceding change without unbounded per-reader queues).
2. **Prefix-indexed lookups (`rs/moq-net/src/model/origin.rs`, `rs/moq-relay/src/session/`)**:
   - Add a prefix-scoped route query on `origin::Inspection` that walks only the relevant prefix subtree/ancestors instead of cloning the full route inventory.
   - Index established sessions in `session::Registry` by root/prefix (taking short lock scopes, copying only matching weak handles before reading per-session grants/subscriptions outside the registry lock so admission and disconnect never stall).
3. **Verification and benchmarks**:
   - Unit tests verifying parity between `snapshot_prefix(&p)` and filtering `snapshot()` across exact-root, ancestor-root, descendant-root, cross-root, scope-narrowed, route-withdrawn, and disconnected sessions.
   - Swole benchmark holding the selected population fixed (e.g., 100 matching publishers) while growing unrelated registrations and routes (10,000 -> 100,000 across 1,000 roots), measuring both collection time and admission contention before and after.

Note: non-blocking relation to the activity serving-stream quest being added in open PR [moq-dev/moq#12241](https://github.com/moq-dev/moq/pull/12241).

Public API: additive scoped snapshot method on `moq_relay::activity::Handle` (and crate/internal `origin::Inspection` helper). Wire: none.

## Closes

- [#12207](https://github.com/moq-dev/moq/issues/12207)
