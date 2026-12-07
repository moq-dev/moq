# [S] Start a takeover identity's HLS broadcaster on its first request

## Goal

`moq_hls::Server` records a takeover identity as current and starts its `Broadcaster` only when the first HTTP request resolves it, eliminating unrequested catalog and init egress on metered origins during the linger window.

Non-goals: changing how a replaced identity's tail continues serving.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10825](https://github.com/moq-dev/moq/issues/10825).

Verified on `main`: `rs/moq-hls/src/server/mod.rs:667-680` (`Follow::poll`) calls `followed.start(inner.serve(broadcast, None))` immediately when `identities.poll_available` yields a takeover, which spawns `WatchCatalog` and subscribes to catalog/media tracks before any request asks for the new identity.

Steps:
- On takeover in `Follow::poll`, record the replacement broadcast identity lazily on `Followed` instead of calling `inner.serve` right away.
- Start the `Broadcaster` on the first request that resolves the new identity in `Server::current` / `Server::identity` (matching cold-path startup, and keeping active `Server::broadcaster` leases working if applicable).
- Add a test with a metered origin verifying that a takeover with no subsequent request reads nothing through the origin, and the first request after takeover starts reading and serves normally.

Public API: none. Wire: none.

## Closes

- [#10825](https://github.com/moq-dev/moq/issues/10825)
