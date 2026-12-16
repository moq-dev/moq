# [S] Return the moq-hls driver directly from Server::new

## Goal

Make `moq_hls::Server::new(origin, config)` return `(Server, Driver)` in 0.23.
Remove the 0.22.x compatibility path that starts the driver on Tokio when the caller
hasn't taken it with `Server::take_driver()`. Keep the HTTP routes and playlists unchanged.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11200](https://github.com/moq-dev/moq/issues/11200)): ✅ overturn the 2026-11-08 settlement in [spawn-audit](/quest/0.22.x/spawn-audit.md) for `moq_hls::Server` and change `Server::new(origin, config) -> (Server, Driver)` directly in `0.23` (cleanest long-term API, no duplicate constructor) (rejected: additive `Server::with_driver` in `0.22.x`; keeping the 2026-11-08 tokio-spawn settlement).

- Return the existing shared `export::Driver` directly. Remove `Server::take_driver`, the stored driver slot, and the automatic Tokio spawn.
- Update `rs/moq-cli`, `rs/moq-hls` tests and examples, docs, and `MIGRATE.md` for 0.23. Keep the simulator coverage for HTTP responses, takeover, and recording after server shutdown.

Public API change is breaking. Every caller drives or spawns the returned driver. No wire changes.

## Related

- [Spawn audit](/quest/0.22.x/spawn-audit.md) - 2026-11-08 settlement superseded here for `moq_hls::Server`
- [HLS follow once](/quest/m4/hls-follow-once.md) - sibling `moq_hls::Server` work
