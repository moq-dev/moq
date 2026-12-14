# [S] Fix @moq/net lite-07 validation parity gaps against Rust

## Goal

Fix `@moq/net`'s five verified `lite-07` validation parity gaps against Rust: closing with `ProtocolViolation` on unknown `AUTH` replies, accepting valid empty ranges ending at `Position(0, 0)`, resetting reserved `Group Start = 2^64 - 1` with `MALFORMED_TRACK` (`0x12`), and enforcing pre-`ANNOUNCE_OK`, out-of-prefix, and initially-unavailable duplicate `(path, Identity)` checks in `Routed`.

Non-goals: `AnnounceStream` 10s write-progress stall timeout (already owned by `/quest/m4/js-announce-edit-deadline.md`) or MOQT FLATE signaling in `js/net/src/ietf/` (dropped per `AGENTS.md`'s low-effort IETF policy; note `js/net/src/lite/group.ts:171` already enforces `deflateBound` on `moq-lite`).

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11185](https://github.com/moq-dev/moq/issues/11185)): ✅ fix the five `@moq/net` `lite-07` validation gaps below in `0.22.0`, leave the `AnnounceStream` stall timeout to [js-announce-edit-deadline](/quest/m4/js-announce-edit-deadline.md), and drop JS `ietf/` MOQT FLATE signaling (rejected: splitting JS MOQT FLATE into `0.24`).

1. **`AUTH` unknown reply type (`js/net/src/lite/auth.ts:170,196`)**: Throw `ProtocolViolation` instead of plain `Error` so `closeViolation` closes the session (matching `rs/moq-net/src/lite/auth.rs:185`).
2. **Empty `SUBSCRIBE`/`SUBSCRIBE_UPDATE` ranges ending at `Position(0, 0)` (`js/net/src/lite/subscribe.ts:565,668`)**: Accept valid empty ranges such as `[Position(0, 0), Position(0, 0))` and `[None, Position(0, 0))` instead of throwing `EMPTY_RANGE` (matching `rs/moq-net/src/lite/subscribe.rs:426-445` and `draft-lcurley-moq-lite.md:794`).
3. **Reserved `Group Start = 2^64 - 1` (`js/net/src/lite/{group.ts:55,subscriber.ts:3744-3746}`)**: Map reserved `Group Start = 2^64 - 1` (`RangeError` from `GroupProducer`) to `StreamCode.MalformedTrack` (`0x12`) instead of `StreamCode.Internal` (`0x0`), matching Rust (`rs/moq-net/src/error.rs:661-663`) and `draft-lcurley-moq-lite.md:96`.
4. **`Routed` pre-`ANNOUNCE_OK` and out-of-prefix non-routing claims (`js/net/src/lite/routed.ts:543-619`)**: Reject announce messages arriving before the first `ANNOUNCE_OK` and reject non-routing claims outside requested prefixes (`#asked`), matching `rs/kixel-net/src/route/relay.rs:1524,2536-2547`.
5. **`Routed` duplicate `(path, Identity)` when initially `Unavailable = 1` (`js/net/src/lite/routed.ts:368-388,569-572,591`)**: Track all live `(path, Identity)` claims (not only `#byPath` entries with `live.taken == true`) so a duplicate `ANNOUNCE_START` for an initially-unavailable claim is rejected per `draft-lcurley-moq-lite.md:346`.
- Add unit tests in `js/net` for all five items and run `just test interop --all`.

Public API: none. Wire: conforms to published `moq-lite-07`.

## Closes

- [#11185](https://github.com/moq-dev/moq/issues/11185)

## Related

- [js/net closes a session whose Announce Stream stalls](/quest/m4/js-announce-edit-deadline.md) - tracks item 4c (`AnnounceStream` 10s stall timeout)
