# Replace per-group error codes with permanent skip and retryable abort

## Goal

Before `0.22.0` freezes the public API and `moq-lite-07`, replace per-group arbitrary error codes and per-group error tombstones across `moq-net`, `@moq/net`, `moq-ffi`, `libmoq`, language wrappers, and `moq-lite-07-wip` with a permanent-skip versus retryable-abort model, so tracks never store arbitrary per-group error history.

Non-goals: removing Track or Session error codes (which are O(1) per track or session and carry auth, routing, and recording semantics); removing relay `Max Age` staleness dedup; changing `moq-lite-05/06` or `moq-transport` wire formats; adding a truncated-tail flag to `GROUP_END`.

## Plan

Decided 2026-11-30 (maintainer, `/quest-plan` on group aborts and per-group error storage):

- Goal and milestone: ✅ replace per-group arbitrary error codes and per-group error tombstones across Rust, JS, FFI, bindings, and `moq-lite-07-wip` in `m2` before `0.22.0`, keeping Track and Session errors, relay `Max Age` dedup, and legacy wire formats intact (rejected: narrowing to public API cleanup only in `m2` and deferring internal/wire cleanup to `m4`; dropping the work).
- Group and frame producer API: ✅ `group::Producer` keeps `finish()`, `finish_at(end)`, `skip()` (permanent: resets active readers, frees frames, records `key..key+1` in the boolean `Skips` set), and error-less `abort()` (temporary/retryable: resets active readers and removes the copy from cache with zero track-level tombstone, documenting and matching Rust `Drop` without a warning); `frame::Producer` keeps error-less `abort()` (matching `Drop`); delete `group::Finished::abort`. Mirror identically across Rust, JS (`@moq/net`), `moq-ffi`, `libmoq`, and language wrappers (rejected: naming the retryable teardown `close()`, which could be confused with a clean close; Rust `Drop`-only with no `abort()` method; keeping `err` on `abort()`; keeping `group::Finished::abort`).
- Track and `Requests` range drops: ✅ no `xxx_to` methods: delete `track::Producer::skip_to` and `track::Producer::drop_to` (introduced by [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961)) and keep range `skip_groups(range)` and error-less `drop_groups(range)` on `Requests` (meaning non-permanent absent / `NotFound`, matching `FillGroups::drop_groups`, used by `moq-stats` re-holds and `moq-archive` pruned groups) (rejected: deleting `Requests::drop_groups` too; keeping `skip_to`/`drop_to`; keeping `err: StreamError` on `drop_to`/`drop_groups`).
- `moq-lite-07-wip` wire format: ✅ split `SUBSCRIBE_DROP` on `moq-lite-07-wip` into three error-code-free messages saving a byte each: `SUBSCRIBE_DROP` (`0x2`: `[Group Start, Group End)` for non-permanent, subscription-scoped drops across all budgets, including `Publisher Max Age` and lost-header resets; never cached as a track-wide absence that suppresses independent fills or failover), `SUBSCRIBE_SKIP` (`0x3`: `[Group Start, Group End)` permanent skip, superseding any copy that has not finished the original group, including open, aborted, and mid-group capped copies, while leaving an original-end finished group immutable), and `SUBSCRIBE_OLD` (`0x5`: `[Group Start, Group End)` plus `Max Age (i)` in plain ms for finite budget-scoped staleness). Keep Group Stream `RESET_STREAM` codes (`SKIP` for permanent skip versus retryable delivery resets like `EVICTED`/`OLD`/`TOO_FAR_BEHIND`/`CANCELLED`) and `FIN`-without-`GROUP_END` for kept prefixes; update `drafts/draft-lcurley-moq-lite.md`, Rust and JS codecs, and `rs/moq-net/verify/subscribe/{SubscribeAccounting,SubscribeDedup}.tla` (rejected: single `SUBSCRIBE_DROP` with a `Reason` varint; keeping `SUBSCRIBE_DROP` `Error Code` unchanged; dropping `Max Age` staleness dedup; adding a truncated-tail flag to `GROUP_END`).
- Sequencing with open PR [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961): ✅ let `#9961` (`moq-net-publisher-accounting`) land as-is, have this epic require it, and remove `skip_to`/`drop_to` alongside the group abort/skip and tombstone cleanup, before [lite07-wire-invariants](/quest/m2/lite07-wire-invariants/README.md)'s drop/cache proofs and [lite07-finalize](/quest/m2/lite07-finalize.md) (rejected: iterating on `#9961` first before it merges).

Public API: breaking across `moq-net`, `@moq/net`, `moq-ffi`, `libmoq`, and language wrappers. Wire: changes `moq-lite-07-wip` only (`SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, `SUBSCRIBE_OLD`).

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - introduces the append-only `Producer` and `Requests` split (plus `skip_to`/`drop_to`) and differential parity harness that this epic reshapes

## Related

- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - waits on this epic before freezing `moq-lite-07`
- [Audit and simplify niche features in moq-net's model](/quest/m4/simplify-net-model.md) - post-0.22 model audit whose drop-reason accounting simplification lands here early
