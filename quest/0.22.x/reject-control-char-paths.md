# [S] Refuse control characters in broadcast paths at publish time

## Goal

Publishing or forwarding a broadcast whose path holds a control character is refused for that broadcast alone, in Rust and JS, without ending the session that carried it.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12810](https://github.com/moq-dev/moq/issues/12810)):
- ✅ Refuse control characters at publish time, next to the existing `*` and `.`/`..` checks (rejected: rejecting in `Path::validate`, because it also runs on wire decode where a failure closes the whole session as `PROTOCOL_VIOLATION` at `rs/moq-net/src/lite/subscriber/route_stream.rs:567`; escaping at every log site such as `rs/moq-relay/src/web.rs:1161`; closing).

Guidance:

1. **Keep `Path::validate` and `Prefix` exempt**:
   - Do not reject control characters in `rs/kixel-net/src/path/mod.rs:101` (`validate`) or `js/net/src/path.ts` (`spelling`): wire decoding must stay backwards compatible with deployed peers and never tear down a session on one bad broadcast name.
   - `Prefix` must stay exempt because the auth tally constructs `"{child}\0"` as a segment-order sentinel and `.expect()`s that it parses (`rs/moq-net/src/auth/tally.rs:273`, `js/net/src/auth_tally.ts:176`).
2. **Rust (`rs/kixel-net` and `rs/moq-net`)**:
   - Add an additive variant (e.g. `ControlChar`) to the `#[non_exhaustive]` `kixel_net::path::Error` (`rs/kixel-net/src/path/mod.rs:55-82`) and map it explicitly in `rs/moq-net/src/path.rs:44-53` (`From<Error> for DecodeError`).
   - Reject any path with `path.as_str().chars().any(char::is_control)` (C0 `U+0000..=U+001F`, DEL `U+007F`, C1 `U+0080..=U+009F`) in `publish_path` (`rs/moq-net/src/model/origin.rs:2042`, right beside `nameable` at `:2094` and the `.`/`..` check), which covers local publish (`:3495`), forwarded claims (`Announcing::new` at `:4055`), and direct requests (`validate_direct_path` at `:2052`).
   - Verify every wire subscriber drops only the offending claim/namespace without ending the session:
     - `moq-lite-07` routed (`rs/moq-net/src/lite/subscriber/routed.rs:1363-1377`) already turns `origin.forward` errors into `RouteRefusal::Scope`, and `moq-lite-06` (`rs/moq-net/src/lite/subscriber.rs:4747-4755`) already marks the route `Declined`.
     - `moq-transport` `PUBLISH_NAMESPACE` (`rs/moq-net/src/ietf/subscriber.rs:2606,2900`) already withdraws only that request, but `NAMESPACE` on a `SUBSCRIBE_NAMESPACE` stream (`rs/moq-net/src/ietf/subscriber.rs:1871-1880`) currently ignores only `StreamError::Unauthorized` and propagates other `start_announce` errors: ignore `Error::Path(_)` per-namespace there so a peer's control-character namespace does not end the session.
   - `rs/moq-ffi` has no separate path validator; errors propagate from `moq-net` unchanged.
3. **JS (`js/net`)**:
   - Reject control characters matching Rust's `char::is_control()` (`/\p{Cc}/u`, i.e. `U+0000..=U+001F` and `U+007F..=U+009F`) in `publishPath` (`js/net/src/origin.ts:733-745`).
   - Also reject them in `originWire.accepts` (`js/net/src/origin.ts:2345-2353`), alongside the `*` check, so `forwardAnnounced` (`js/net/src/connection/forward.ts:235`) skips only the offending claim instead of throwing out of `receive` and downgrading discovery for the whole session.
   - Update the embedded-NUL claim fixture in `js/net/src/connection/forward.test.ts:219` (`"pool/a\0b"`), and add tests in both Rust and JS proving local publish rejects control characters and a peer forwarding a control-character path alongside a valid path loses only the bad broadcast while the session and valid broadcast stay up.
4. **Draft and interop**:
   - Update `drafts/draft-lcurley-moq-lite.md:68-72` in the same PR to state that publishable broadcast paths exclude control characters (while wire framing remains unchanged so peers refuse per broadcast rather than closing the session).
   - Run `just test interop --all` per cross-package wire/draft rules.

Public API: additive (`#[non_exhaustive]` `path::Error` variant in Rust; JS `publishPath` continues throwing `Error`). Wire: backwards-compatible publish-time restriction documented in `drafts/draft-lcurley-moq-lite.md` (no wire decode `PROTOCOL_VIOLATION` change).

## Closes

- [#12810](https://github.com/moq-dev/moq/issues/12810)
