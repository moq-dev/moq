# [M] Resolve cross-broadcast catalog references in HLS and WHEP export

## Goal

`moq export hls` and `moq export webrtc --listen` serve only the named broadcast
over HTTP, while tracks and includes their catalog references in other
broadcasts (such as a transcoded broadcast pointing back to `../source`) still
play as long as the command's session can read them, and any refused reference
is logged with its path.

Non-goals: exposing referenced broadcasts directly over HTTP; widening the
session's MoQ authorization grant; changing `moq export rtmp` or
`moq export srt` (which already pass the unscoped origin); changing
`moq_hls::Server::new`'s return type (tracked for 0.23).

## Plan

Decided 2026-12-22 (maintainer, PR #13062): ✅ allow HTTP export listeners (HLS and
WHEP) to resolve catalog references through an optional unscoped origin on
Config while serving only the named broadcast: matches RTMP/SRT listeners and
lets transcoded broadcasts export without `Server` watching every announcement,
at the trade-off that a catalog can serve any broadcast the command's session
can read and adds a Config field on HLS/WebRTC (rejected: CLI middleware
filtering with unscoped `Server` origin; failing loudly instead of resolving
cross-broadcast references).

- **HLS server & CLI (`rs/moq-hls/src/server/mod.rs`, `rs/moq-cli/src/hls.rs`)**:
  - Keep `moq_hls::Server::new`'s `origin` as what may be served over HTTP and
    watched by `_watch` (`server/mod.rs:422`).
  - Add an optional reference origin field (e.g.,
    `pub references: Option<moq_net::origin::Consumer>`) on
    `#[non_exhaustive] moq_hls::server::Config` (additive in `0.22.x`). Default
    to `None`, falling back to the served `origin`, and require the same
    `origin.root()` since catalog references resolve relative to the catalog's
    path.
  - Use the reference origin in `Inner::serve` (`server/mod.rs:615-619`) for
    both `moq_mux::Source::pinned(...)` (track `broadcast` references) and
    `export::include::Sources` (root `include` entries).
  - In `rs/moq-cli/src/hls.rs:285-298`, keep scoping the served origin to
    `name` and pass the command's unscoped `origin` on `moq_hls::server::Config`.
  - Note: open PR #12405 also touches `rs/moq-hls/src/server/mod.rs`; keep this
    additive `Config` field compatible with
    [hls-server-no-tokio-spawn](/quest/0.23/hls-server-no-tokio-spawn.md).
- **WHEP server & CLI (`rs/moq-webrtc/src/server/whep.rs`, `rs/moq-webrtc/src/server/mod.rs`, `rs/moq-cli/src/webrtc.rs`)**:
  - Give `moq-webrtc`'s WHEP listener the same served-vs-reference origin split,
    additively in `0.22.x`:
    - Add an optional reference origin on `#[non_exhaustive] whep::Request`
      (defaulting to `subscriber`, requiring the same `root()`), used to build
      `moq_mux::Source::new(...)` in `whep::resolve` (`whep.rs:250`) while
      `subscriber.follow(path, None)` still enforces what may be served.
    - Provide an additive WHEP router configuration/builder on
      `moq_webrtc::server::Server` (keeping `Server::subscribe_router`
      unchanged) so `rs/moq-cli/src/webrtc.rs:73-80` watches and serves only
      the scoped broadcast while passing its unscoped `origin` for catalog
      references.
- **Refused reference logging**:
  - When a catalog track reference or `include` entry is refused (outside the
    reference origin's scope or `StreamError::Unauthorized`), log a warning
    that includes the refused path rather than silently dropping it or logging
    only at `debug` without the path.
- **Docs**:
  - Update `doc/bin/hls.md` (and `moq-hls` / `moq-webrtc` rustdoc) to note that
    HTTP requests serve only the named broadcast while catalog track references
    and includes resolve through the reference origin (the command's session
    origin in the CLI) within its grant.
- **Tests**:
  - HLS: a broadcast whose catalog references a video rendition in `../source`
    lists it in `master.m3u8` and plays its segments; requesting `source`
    directly over HTTP returns `404`; a reference outside the session's grant
    stays refused and logs its path.
  - WHEP: a broadcast whose catalog references a track in `../source`
    negotiates and plays over WHEP; requesting `source` directly over HTTP
    returns `404`; a reference outside the session's grant stays refused and
    logs its path.

Public API impact: additive only in `0.22.x` (`#[non_exhaustive]` fields on
`moq_hls::server::Config` and `moq_webrtc::server::whep::Request`, plus an
additive WHEP router constructor/config on `moq_webrtc::server::Server`). No
breaking API changes and no wire changes.

## Closes

- [#13057](https://github.com/moq-dev/moq/issues/13057)

## Related

- [Return the moq-hls driver directly from Server::new](/quest/0.23/hls-server-no-tokio-spawn.md) - compatible 0.23 `moq_hls::Server::new` change
