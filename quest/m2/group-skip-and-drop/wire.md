# [M] Split lite-07 SUBSCRIBE_DROP into SUBSCRIBE_DROP, SUBSCRIBE_SKIP, and SUBSCRIBE_OLD

## Goal

On `moq-lite-07-wip`, `SUBSCRIBE_DROP` carries no `Error Code` field: Subscribe Streams carry three distinct, error-code-free messages (`SUBSCRIBE_DROP` `0x2`, `SUBSCRIBE_SKIP` `0x3`, and `SUBSCRIBE_OLD` `0x5` with `Max Age` in plain ms) across Rust (`rs/moq-net`), TypeScript (`js/net`), `drafts/draft-lcurley-moq-lite.md`, and `rs/moq-net/verify/subscribe/SubscribeDedup.tla`.

Non-goals: changing `moq-lite-05/06` or `moq-transport` wire formats; changing `SUBSCRIBE_END.Error Code` (Track errors stay); changing `GROUP_END` or `RESET_STREAM` codes.

## Plan

Follows the settled wire decision in the [epic Plan](/quest/m2/group-skip-and-drop/README.md) once [model-and-api](/quest/m2/group-skip-and-drop/model-and-api.md) reduces `track::Hole` and `DropSet` to `Skip`, `Drop`, and `Old(max_age)`.

Wire layout on `moq-lite-07-wip` (Subscribe Stream publisher responses, alongside `0x1` `SUBSCRIBE_END` and `0x4` `SUBSCRIBE_START`):

- `SUBSCRIBE_DROP` (`Type = 0x2`): `Group Start (i)`, `Group End (i)` (exclusive; `Group End <= Group Start` is `PROTOCOL_VIOLATION`). Non-permanent drop covering all budgets (origin absent/`NotFound`, `Publisher Max Age` expiry, or a Group Stream reset that may have lost its `GROUP` header). Ends active readers of affected groups unless another stream already completed the group; does not contradict a cached group.
- `SUBSCRIBE_SKIP` (`Type = 0x3`): `Group Start (i)`, `Group End (i)` (exclusive; `Group End <= Group Start` is `PROTOCOL_VIOLATION`). Permanent skip declared by the original publisher (never produced, cached by relays in boolean `Skips`, forbids later group creation, ignored with warning if a group already arrived).
- `SUBSCRIBE_OLD` (`Type = 0x5`): `Group Start (i)`, `Group End (i)` (exclusive; `Group End <= Group Start` is `PROTOCOL_VIOLATION`), `Max Age (i)` in plain milliseconds (no `ms + 1` offset, since `Publisher Max Age` expiry sends `SUBSCRIBE_DROP` instead). Settles downstream readers with `Max Age <=` this value whose ranges cover above the start; wider readers still refetch.

Scope:

1. **Draft (`drafts/draft-lcurley-moq-lite.md`):**
   - Replace `SUBSCRIBE_DROP`'s `Error Code` and optional `Max Age` with `SUBSCRIBE_DROP` (`0x2`), `SUBSCRIBE_SKIP` (`0x3`), and `SUBSCRIBE_OLD` (`0x5`), update the Group Stream reset cross-references (`GROUP` lost on plain/WebTransport reset names the group in `SUBSCRIBE_DROP` or `SUBSCRIBE_OLD` for live-budget expiry, and a cut `GROUP_END`'s inner starts in `SUBSCRIBE_SKIP`), and update the lite-07 changelog.
   - Keep `StreamError::Skip` (`0x3A`) in the Stream Error Codes registry for Group Stream `RESET_STREAM` when `group.skip()` resets an open stream (and document that `SUBSCRIBE_SKIP` replaces `SUBSCRIBE_DROP(SKIP)` on the Subscribe Stream).
2. **Rust and JS codecs and sessions (`rs/moq-net/src/lite/`, `js/net/src/lite/`):**
   - Update `SubscribeResponse` encode/decode for `lite-07-wip` in both Rust and JS (keeping `lite-03` through `lite-06` decoding/encoding unchanged).
   - Update `lite/publisher` and `lite/subscriber` in Rust and JS to emit and handle `SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, and `SUBSCRIBE_OLD` directly without mapping through arbitrary `StreamError` codes.
3. **Formal spec (`rs/moq-net/verify/subscribe/`):**
   - Update `SubscribeDedup.tla` comments and actions if needed to match the `SUBSCRIBE_DROP` / `SUBSCRIBE_SKIP` / `SUBSCRIBE_OLD` wire messages, and run the `verify-subscribe` TLA+ model checker.

Validation:
- `just drafts check`
- `just check`
- `verify-subscribe` TLA+ model check
- `just test interop --all` (verifying Rust/JS `lite-07-wip` interop and `lite-06` backward compatibility)

Public API: none (wire-only; public API already changed in [model-and-api](/quest/m2/group-skip-and-drop/model-and-api.md)). Wire: breaking on unpublished `moq-lite-07-wip` only (`0x2` `SUBSCRIBE_DROP`, `0x3` `SUBSCRIBE_SKIP`, `0x5` `SUBSCRIBE_OLD`); `lite-01` through `lite-06` and `moq-transport` unchanged.

## Required

- [Drop per-group error codes and tombstones in moq-net, @moq/net, and bindings](/quest/m2/group-skip-and-drop/model-and-api.md) - removes per-group error codes and tombstones so `Hole` and `DropSet` map 1:1 to `SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, and `SUBSCRIBE_OLD`
