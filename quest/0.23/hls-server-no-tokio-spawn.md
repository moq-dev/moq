# [S] Drive moq-hls Server through a kio driver instead of spawning on tokio

## Goal

Change `moq_hls::Server::new(origin, config)` to return `(Server, Driver)` so `Server` drives its path followers and broadcaster export drivers through a caller-polled `kio` driver rather than spawning directly on tokio, letting `Server::respond` and `Server::broadcaster` run under `kio::clock::sim` and arbitrary executors.

Non-goals: adding a duplicate additive `Server::with_driver` constructor in `0.22.x` or changing `Server::router()`'s HTTP routes or HLS playlist format.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11200](https://github.com/moq-dev/moq/issues/11200)): ✅ overturn the 2026-11-08 settlement in [spawn-audit](/quest/m3/spawn-audit.md) for `moq_hls::Server` and change `Server::new(origin, config) -> (Server, Driver)` directly in `0.23` (cleanest long-term API, no duplicate constructor) (rejected: additive `Server::with_driver` in `0.22.x`; keeping the 2026-11-08 tokio-spawn settlement).

- Verified in `rs/moq-hls/src/server/mod.rs:155,395,554,578`: only two `tokio::spawn` calls tie `Server` to tokio (`Server::followed` spawning `Follow::poll` and `Inner::serve` spawning each broadcaster's `export::Driver::run()`). Everything underneath (`Follow`, `Broadcaster`/`export::Driver` backed by `kio::Tasks`, and `Server::respond`) is already `kio`-native.
- Return `(Server, server::Driver)` from `Server::new(origin, config)`, pushing follower tasks and broadcaster `export::Driver` tasks into a shared `kio::Tasks` inside `server::Driver` (cancelling cleanly when `Server` or a `Followed` entry drops, preserving today's abort-on-drop semantics).
- Update callers (`rs/moq-cli`, `rs/moq-hls` tests/examples, docs, and `MIGRATE.md` for `0.23`) to drive or spawn the returned `server::Driver`.
- Add a `kio::clock::sim` test running `Server::respond` and `Server::broadcaster` end-to-end with zero tokio runtime.

Public API: breaking (`moq_hls::Server::new` returns `(Server, Driver)` instead of `Server`). Wire: none.

## Closes

- [#11200](https://github.com/moq-dev/moq/issues/11200)

## Related

- [Spawn audit](/quest/m3/spawn-audit.md) - 2026-11-08 settlement superseded here for `moq_hls::Server`
- [HLS lazy takeover broadcaster](/quest/0.22.x/hls-lazy-takeover-broadcaster.md) - touches `Follow::poll` / `Inner::serve`
- [HLS follow once](/quest/m4/hls-follow-once.md) - sibling `moq_hls::Server` work
