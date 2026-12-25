# [S] Fix JS @moq/net moq-lite validation, consumeBroadcast paths, and NotFound errors

## Goal

`@moq/net` validates direct paths in `consumeBroadcast` on both `moq-lite` and IETF sessions, decodes peer `StreamCode.NotFound` (`0x33`) resets into the documented `NotFound` subclass, matches `rs/moq-net`'s `moq-lite` `SETUP` `PARAM_PATH` and 27-byte `Group` header validation, and deduplicates lite-07 retunes in linear time.

Non-goals: adding `ranges` or `liveEdges` session limits in retiring `js/net` (Rust `Limits.ranges` defaults to `None` and `Limits.live_edges` is a receive-side cache-shedding pool that `rust2-wasm` brings in `0.23`), or breaking any `@moq/net` public API.

## Plan

Decided 2026-12-24 (maintainer, wire parity audit + plan review): ✅ drop `ranges` and `liveEdges` from `js/net` ahead of `0.23` JS retirement since Rust's `ranges` defaults to `None` and `live_edges` is a receive-side cache-shedding pool `js/net` lacks (rejected: inventing a finite `ranges` cap or building a receive-side `liveEdges` cache-shedding budget in retiring `js/net`; exposing public configurable `Limits` on `ConnectProps`/`AcceptProps`).

Steps:

1. **Direct-path validation (`consumeBroadcast`)**:
   - Call `unpublishable()` (matching `rs/moq-net/src/session.rs:747-752` -> `origin::validate_direct_path` at `rs/moq-net/src/model/origin.rs:2060`) in both `js/net/src/lite/connection.ts:407` and `js/net/src/ietf/connection.ts:302`, rejecting `*`, `.`, `..`, control characters, and paths deeper than 32 segments.
2. **Error class parity (`NotFound`)**:
   - Add `if (code === StreamCode.NotFound) return new NotFound({ cause: err });` in `fromTransport` (`js/net/src/error.ts:606-610`) so peer `0x33` resets satisfy `err instanceof NotFound` as promised by `Stream`'s JSDoc (`js/net/src/error.ts:191-193`).
3. **Wire validation & linear retune dedup**:
   - Match Rust's exact `request_target` validation (`rs/moq-net/src/lite/setup.rs:356-367`) for `SETUP` `PARAM_PATH` (`js/net/src/lite/setup.ts:334-335`): valid UTF-8, reject `:` only in the text before the first `/` or `?` (keeping `/room:1` and `/a:b@c/...` valid), validate every byte against RFC 3986 `target_byte` (pchar, `/`, `?`, `%HH`), and keep the temporary relative-target allowance (`room`, `room/live?auth=a`) for released Unix clients.
   - Cap `Group` header decode (`js/net/src/lite/group.ts:69-75`) at `27` bytes (`3 * 9`, matching `Group::MAX_SIZE` in `rs/moq-net/src/lite/group.rs:165` where `varint::MAX_LEN = 9` at `rs/moq-net/src/coding/varint.rs:22` and `rs/moq-net/src/lite/group/test.rs:87`).
   - Replace the $O(n^2)$ `retuned.some(([tuned]) => tuned === id)` scan in lite-07 `LiveRanges.apply` (`js/net/src/lite/subscribe.ts:966`) with a `Set`, matching `rs/moq-net/src/lite/subscribe.rs:1254-1261`.
4. Add unit tests covering each fix and run `just ci`.

Public API: none (`NotFound` already subclasses `Stream` in `@moq/net`; peer `StreamCode.NotFound` resets now instantiate it as documented). Wire: aligns JS `moq-lite` validation with `rs/moq-net` and `draft-lcurley-moq-lite.md`.

## Related

- [Make Connection.Session's consumeBroadcast required in @moq/net](/quest/0.23/js-session-consume-broadcast-required.md) - `0.23` API tightening for `consumeBroadcast`
