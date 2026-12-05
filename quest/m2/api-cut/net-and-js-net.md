# [M] Core protocol API cuts across moq-net and @moq/net

## Goal

Remove duplicate and IETF-only `moq_net::Error` variants, make local-only `with_range`/`withRange` internal, drop unused `@moq/net/zod` and `readJson`/`readString` helpers, and close remaining small `moq-net`/`@moq/net` ergonomics and parity gaps before `0.22.0` freezes.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ land all three core protocol trims in `m2` (rejected: keeping public `with_range`/`withRange`; landing `Error` + `@moq/net/zod` only; skipping).

Scope:

1. **`moq_net::Error` deduplication (`rs/moq-net/src/error.rs`):**
   - Fold the 14 flat duplicate variants (`Unroutable`, `WrongSize`, `ProtocolViolation`, `Expired`, `Unsupported`, `TooManyRequests`, `FrameTooLarge`, `GroupTooLarge`, `TimestampMismatch`, `GoingAway`, `GoawayTimeout`, `MalformedTrack`, `Version`, `App(u16)`) into `Error::Session(SessionError)` / `Error::Stream(StreamError)` so every registry condition has one representation. Fix downstream matches such as `rs/moq-webrtc/src/server/whep.rs:239` (which matched `Error::Unroutable` and missed `Error::Stream(StreamError::Unroutable)`, returning 500 instead of 404).
   - Fold the 3 path variants (`InvalidPath`, `NavigationSegment`, `Path(path::Error)`) into `Error::Path(path::Error)`.
   - Delete the 2 zero-caller IETF-only variants (`InvalidJoiningRequestId`, `UnsupportedExtension`).
2. **Hide `with_range` / `withRange` (`rs/moq-net/src/model/track.rs`, `js/net`):**
   - Make `Subscriber::with_range`, `Ordered::with_range`, and JS `withRange` internal (`pub(crate)` / `@internal`), since local-only filtering does not update upstream wire subscriptions and wastes bandwidth.
   - Update the 3 external callers (`js/room/src/chat.ts`, `rs/moq-json/src/window/mod.rs`, `rs/moq-hls/src/export/rendition.rs`) to use real subscription range updates (or `Delay` / `Subscription` bounds) instead of local post-filtering, and remove `Track.Groups` and `Track.Bound` from `@moq/net`'s public API report.
3. **`@moq/net/zod`, `readJson`/`readString`, and `moq-net`/`@moq/net` rough edges:**
   - Delete `@moq/net/zod` (`js/net/src/zod.ts`), remove the `zod` peerDependency from `js/net/package.json`, and remove `readJson` / `readString` from `js/net/src/group.ts` and `js/net/src/track.ts` (no Rust counterpart; zero external callers).
   - Hide internal JS methods `Group.Producer.mirror()` and `Track.Producer.accept()` (which is invalid on already-accepted tracks).
   - In `rs/moq-net`, add `impl From<Range> for Subscription` and `impl From<Start> for Subscription`, mark `track::Range` and `track::Start` `#[non_exhaustive]`, check whether legacy `origin::Config::max_hops`, `track::Subscriber::newest_group`, and `bandwidth::Viewers::watch`'s fallible return can be cleaned up without breaking callers.
   - In `js/net`, align `Connection.AcceptProps.version` with `ConnectProps.versions`, replace `Broadcast.Listed`/`TracksEvent`'s `datagrams?: boolean` with a `Kind` representation matching Rust, and make `Origin.RouteInfo.identity` required to match Rust.

Regenerate `js/net/api/index.api.md` and run `just test interop --all` if any binding touchpoints move.

Public API: breaking in `moq-net` and `@moq/net` (list every removal/rename in `## Impact`). Wire: none.

## Related

- [Drop track abort](/quest/m2/drop-track-abort.md) - sibling `m2` PR touching `moq-net` and `js/net`
- [Latest readers join live by their Min Age](/quest/m4/readers-range-live.md) - also drops `largest() + with_range(...)` in `moq play` and `@moq/room`
