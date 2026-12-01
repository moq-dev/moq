# [M] Split lite-07 SUBSCRIBE_DROP into SUBSCRIBE_DROP, SUBSCRIBE_SKIP, and SUBSCRIBE_OLD

## Goal

On `moq-lite-07-wip`, `SUBSCRIBE_DROP` carries no `Error Code` field: Subscribe Streams carry three distinct, error-code-free messages (`SUBSCRIBE_DROP` `0x2`, `SUBSCRIBE_SKIP` `0x3`, and `SUBSCRIBE_OLD` `0x5` with `Max Age` in plain ms) across Rust (`rs/moq-net`), TypeScript (`js/net`), `drafts/draft-lcurley-moq-lite.md`, and `rs/moq-net/verify/subscribe/{SubscribeAccounting,SubscribeDedup}.tla`.

Non-goals: changing `moq-lite-05/06` or `moq-transport` wire formats; changing `SUBSCRIBE_END.Error Code` (Track errors stay); changing `GROUP_END` or `RESET_STREAM` codes.

## Plan

Follows the settled wire decision in the [epic Plan](/quest/m2/group-skip-and-drop/README.md) once [model-and-api](/quest/m2/group-skip-and-drop/model-and-api.md) reduces `track::Hole` and `DropSet` to `Skip`, `Drop`, and `Old(max_age)`.

Wire layout on `moq-lite-07-wip` (Subscribe Stream publisher responses, alongside `0x1` `SUBSCRIBE_END` and `0x4` `SUBSCRIBE_START`):

- `SUBSCRIBE_DROP` (`Type = 0x2`): `Group Start (i)`, `Group End (i)` (exclusive; `Group End <= Group Start` is `PROTOCOL_VIOLATION`). Non-permanent drop scoped to this subscription (origin absent/`NotFound`, `Publisher Max Age` expiry, an unjudged `OLD` reset when the subscription holds no finite live-join `Max Age`, or any Group Stream reset that may have lost its `GROUP` header, such as `TOO_FAR_BEHIND`, `EVICTED`, or `CANCELLED` over WebTransport). Settles this subscription's tail/range accounting and ends active readers of this subscription's unfinished live copy (unless another copy already completed the group), while leaving independent fills running and never caching a track-wide `NotFound` that suppresses later fills or failover retries. Does not contradict a cached group.
- `SUBSCRIBE_SKIP` (`Type = 0x3`): `Group Start (i)`, `Group End (i)` (exclusive; `Group End <= Group Start` is `PROTOCOL_VIOLATION`). Permanent skip declared by the original publisher (never produced, or retracted mid-group via `group.skip()`). Cached by relays in boolean `Skips` and forbids later group creation. Supersedes any cached copy that has not finished the original group (open, aborted, or closed at a mid-group transport cap / `back_cut`) by resetting its active readers with `SKIP`, freeing its frames, and recording the keys in `Skips`. When `group.skip()` resets an open Group Stream whose reset may lose the header (or over WebTransport), the publisher also sends `SUBSCRIBE_SKIP` so relays record it in `Skips` and frame readers do not hang. Only a `SUBSCRIBE_SKIP` naming a copy that finished the original group is contradictory (kept and warned; update `NoContradictorySkip` in `SubscribeAccounting.tla:449` accordingly).
- `SUBSCRIBE_OLD` (`Type = 0x5`): `Group Start (i)`, `Group End (i)` (exclusive; `Group End <= Group Start` is `PROTOCOL_VIOLATION`), `Max Age (i)` in plain milliseconds (no `ms + 1` offset). Sent only when a finite `Max Age` judged the groups stale (either the largest finite `Max Age` of covering live joins, or the narrowest finite live-join `Max Age` for a drop with no verdict of its own). For an unjudged `OLD` drop queued while waiting for the first `SUBSCRIBE_START`, the advertised `Max Age` must not exceed the narrowest finite live-join `Max Age` observed while the drop was queued (preserving `rs/moq-net/src/lite/publisher.rs:12004`), so a later budget widening before flush never advertises a wider `Max Age` than what could have dropped the group. When no finite live-join `Max Age` applies (e.g., `Publisher Max Age` expiry, or a subscription holding only unlimited live joins and history ranges whose upstream stream was reset `OLD`), the publisher sends `SUBSCRIBE_DROP` instead of `SUBSCRIBE_OLD(0)`. Settles downstream readers with `Max Age <=` this value whose ranges cover above the start; wider readers still refetch.

Scope:

1. **Draft (`drafts/draft-lcurley-moq-lite.md`):**
   - Replace `SUBSCRIBE_DROP`'s `Error Code` and optional `Max Age` with `SUBSCRIBE_DROP` (`0x2`), `SUBSCRIBE_SKIP` (`0x3`), and `SUBSCRIBE_OLD` (`0x5`), specify that `SUBSCRIBE_DROP` is subscription-scoped (never cached as a track-wide absence suppressing independent fills), specify that `SUBSCRIBE_SKIP` supersedes copies that have not finished the original group (open, aborted, or mid-group capped) while leaving finished groups immutable, specify that `SUBSCRIBE_OLD` is used only for finite `Max Age` (bounding queued unjudged `OLD` drops by the narrowest budget observed while queued, and falling back to `SUBSCRIBE_DROP` when no finite live-join `Max Age` exists), update the Group Stream reset cross-references (`GROUP` lost on plain/WebTransport reset names the group in `SUBSCRIBE_DROP`, `SUBSCRIBE_OLD` for finite live-budget expiry, or `SUBSCRIBE_SKIP` for `RESET_STREAM(SKIP)`, and a cut `GROUP_END`'s inner starts in `SUBSCRIBE_SKIP`), and update the lite-07 changelog.
   - Keep `StreamError::Skip` (`0x3A`) in the Stream Error Codes registry for Group Stream `RESET_STREAM` when `group.skip()` resets an open stream (and document that `SUBSCRIBE_SKIP` replaces `SUBSCRIBE_DROP(SKIP)` on the Subscribe Stream).
2. **Rust and JS codecs and sessions (`rs/moq-net/src/lite/`, `js/net/src/lite/`):**
   - Update `SubscribeResponse` encode/decode for `lite-07-wip` in both Rust and JS (keeping `lite-03` through `lite-06` decoding/encoding unchanged).
   - Update `lite/publisher` and `lite/subscriber` in Rust and JS to emit and handle `SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, and `SUBSCRIBE_OLD` directly without mapping through arbitrary `StreamError` codes.
3. **Formal spec (`rs/moq-net/verify/subscribe/`):**
   - Update `SubscribeAccounting.tla` (`NoContradictorySkip` at line 449 for unfinished/capped versus finished groups) and `SubscribeDedup.tla` (subscription-scoped `SUBSCRIBE_DROP`, finite `SUBSCRIBE_OLD`, and queued `OLD` budget preservation) to match `SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, and `SUBSCRIBE_OLD`, and run the `verify-subscribe` TLA+ model checker.

Validation:
- `just drafts check`
- `just check`
- `verify-subscribe` TLA+ model check
- `just test interop --all` (verifying Rust/JS `lite-07-wip` interop and `lite-06` backward compatibility)

Public API: none (wire-only; public API already changed in [model-and-api](/quest/m2/group-skip-and-drop/model-and-api.md)). Wire: breaking on unpublished `moq-lite-07-wip` only (`0x2` `SUBSCRIBE_DROP`, `0x3` `SUBSCRIBE_SKIP`, `0x5` `SUBSCRIBE_OLD`); `lite-01` through `lite-06` and `moq-transport` unchanged.

## Required

- [Drop per-group error codes and tombstones in moq-net, @moq/net, and bindings](/quest/m2/group-skip-and-drop/model-and-api.md) - removes per-group error codes and tombstones so `Hole` and `DropSet` map 1:1 to `SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, and `SUBSCRIBE_OLD`
