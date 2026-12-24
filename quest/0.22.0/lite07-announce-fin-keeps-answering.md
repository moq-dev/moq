# [S] Keep answering lite-07 announce requests after peer FIN on shared origins

## Goal

When a `lite-07` peer cleanly finishes its Announce Stream, a Rust session whose publish and subscribe origins share one route node withdraws only what the peer announced while continuing to answer the peer's previously requested prefixes (including later announcements and grant narrowings), matching `drafts/draft-lcurley-moq-lite.md` and `js/net`.

Non-goals: wire changes; changing `kixel-net` link teardown behavior (`rs/kixel-net/src/link/service.rs:335` keeps the full close).

## Plan

Imported 2026-12-24 from [moq-dev/moq#13678](https://github.com/moq-dev/moq/issues/13678).

### Code context

- `drafts/draft-lcurley-moq-lite.md:311`: clean FIN ends the peer's Announce Stream and withdraws all routes and claims sent on it, while the peer keeps answering previously requested prefixes.
- `rs/kixel-net/src/route/node.rs:973` (`Stream::finished`) calls `State::close` (`:1055`), disconnecting the session's whole key, muting its outbox queue, and tearing down its serving slots.
- `rs/moq-net/src/lite/subscriber/route_stream.rs:575-583`: on `Recv::Ended`, calls `self.routed.finish()` (`rs/moq-net/src/lite/subscriber/routed.rs:608`, which calls `self.stream.finished()`) and, when `self.streams.len() == 1`, calls `self.answer.finish()` (`rs/moq-net/src/lite/publisher/routed.rs:831`). Closing and muting the shared key stops `Answer` from sending new `ANNOUNCE_START`s and grant-narrowing retractions.
- `rs/kixel-net/src/link/service.rs:335`: calls `stream.finished()` when a link ends, which still needs the full close.

### Approach

1. Add a `kixel-net` route-node `Stream` operation that withdraws only what the peer announced while keeping the session key, outbox queue, and previously requested prefixes active. Keep `Stream::finished` doing the full close for `rs/kixel-net/src/link/service.rs:335`. (`kixel-net` is exempt from shared semver in `version.json`.)
2. Call the withdraw-only operation from `Routed::finish` (`rs/moq-net/src/lite/subscriber/routed.rs:608`), delete `Answer::finish` (`rs/moq-net/src/lite/publisher/routed.rs:831`), and remove the `self.streams.len() == 1` branch in `rs/moq-net/src/lite/subscriber/route_stream.rs:575-583`.
3. Add Rust tests for a shared-origin `lite-07` session where the peer finishes its Announce Stream and keeps the session open: verify peer-sent claims/routes withdraw, later announcements under requested prefixes still arrive, and grant narrowings still retract held claims.
4. Add a matching JS test in `js/net` (see `#runAnnounce` in `js/net/src/lite/connection.ts`) to verify JS already keeps answering after peer FIN.

Public API: none (`kixel-net` is exempt from shared semver; no `moq-net` public API change). Wire: none.

## Closes

- [#13678](https://github.com/moq-dev/moq/issues/13678)
