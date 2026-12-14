# [S] Expose a route incarnation token matching a resolved broadcast to its route event

## Goal

Applications following an origin's `Routes` (`RouteEvent`) and separately resolving a `broadcast::Consumer` can pair them exactly via an opaque local token wrapping `(Identity, u64)` (`Eq + Hash`, no cross-identity ordering, never serialized on the wire), exposed on `RouteInfo` and via a method on `broadcast::Consumer` (mirrored in JS `@moq/net`), without adding another origin-stamped field to `broadcast::Info`. Non-goals: exposing raw `epoch` as an orderable number across identities, or putting a new token on the wire.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10390](https://github.com/moq-dev/moq/issues/10390)):

- ✅ Expose an opaque struct wrapping `(Identity, u64)` (identity + `RouteInfo::epoch`, implementing `Eq + Hash` with no cross-identity `Ord`) on `RouteInfo` (rejected: exposing raw `pub fn epoch(&self) -> u64` beside `RouteInfo::identity()`; minting a separate local-only `Registration(NonZeroU64)`).
- ✅ Expose the matching getter as a method on `broadcast::Consumer` (returning `Option<...>`, `None` for standalone broadcasts not resolved through an origin) rather than adding another origin-stamped field to `broadcast::Info`, since `broadcast::Info` is shared with `Producer` config (`pool`, `cache_duration`) (rejected: adding a field to `broadcast::Info` beside `path` and `identity`).

Placed in `m3` (additive public API in Rust and JS).

Guidance:

- Name the type and accessor cleanly across Rust (`moq-net`) and JS (`js/net`), e.g. `origin::Incarnation` (or `origin::Registration`) with `route.incarnation()` / `broadcast.incarnation()`, checking existing naming conventions in `rs/moq-net/src/model/origin.rs` and `js/net/src/hop.ts` + `js/net/src/broadcast.ts`.
- Verify that same-identity reconnects that bump `epoch` (arriving as `RouteKind::Update`) produce a distinct token on both `RouteInfo` and any `broadcast::Consumer` resolved from that registration, and that different identities never collide.
- Add unit tests in Rust and JS covering same-identity reconnects (distinct epochs) and distinct-identity restarts across `RouteEvent` and resolved `broadcast::Consumer`.

Public API: additive opaque `(Identity, u64)` token type, accessor on `RouteInfo`, and `Option` accessor method on `broadcast::Consumer` in Rust (`moq-net`) and JS (`@moq/net`). Wire: none.

## Closes

- [#10390](https://github.com/moq-dev/moq/issues/10390)
