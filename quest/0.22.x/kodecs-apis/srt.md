# [M] Adopt kodecs-srt's Listener and Connection API

## Goal

`moq-srt` runs on `kodecs-srt`'s redesigned `Listener` and `Connection` API (replacing the 0.6 `caller`, `MultiplexListener`, `DuplexConnection`, `packet`, `settings`, and `options` modules), deleting MoQ's own dial retry and timeout loop, `on_peer_idle_timeout` abort workaround, `ListenerTask` action/session bookkeeping, and manual local address tracking, with no change to `moq-srt`'s public API or SRT wire behavior.

Non-goals: new SRT features, public API changes, or changing SRT pacing/GSO batching (handled separately in [Coarsen moq-srt playback pacing and send with GSO](/quest/0.22.x/srt-playback-pacing-and-gso.md)).

## Plan

Per [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) (`quest/m1/kodecs-srt/` upstream), `kodecs-srt` adds the new `Listener` and `Connection` types beside the 0.6 API and removes the old API in one breaking release, so `moq-srt` performs a single migration once that release publishes.

- Bump `kodecs-srt` in `Cargo.toml`, `Cargo.lock`, and `rs/Cargo.nix`.
- Rewrite `rs/moq-srt/src/srt.rs` (and update `dial.rs`, `server.rs`, `sim.rs`, `fuzz.rs`, `libsrt.rs`, `passphrase.rs`, and `server/test.rs` as needed) onto `kodecs-srt`'s `Listener` and `Connection` following its `MIGRATE.md` table.
- Delete the workarounds `kodecs-srt` now owns:
  - The dial retry and timeout loop in `rs/moq-srt/src/srt.rs` (`call`).
  - The `on_peer_idle_timeout` abort workaround (`rs/moq-srt/src/srt.rs:395-399`), using `Connection`'s real abort API.
  - The `OpenConnection` action and session bookkeeping in `ListenerTask` (`rs/moq-srt/src/srt.rs:510-670`).
  - Manual `local_addr` tracking where `Listener` no longer requires it.
- Verify no `kodecs_srt` types leak into `moq-srt`'s public API, and run `cargo test -p moq-srt` plus SRT interop tests.

Public API: none. Wire: none.

## Waiting

- moq-dev/kodecs: a `kodecs-srt` release ships the new `Listener` and `Connection` API and removes the 0.6 API. Check: `quest/m1/kodecs-srt/` is gone from `moq-dev/kodecs`'s `main`, and crates.io lists that release.

## Related

- [moq-dev/moq#13220](https://github.com/moq-dev/moq/issues/13220) - tracking issue for adopting redesigned kodecs APIs
- [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) - upstream API redesign plan
- [Coarsen moq-srt playback pacing and send with GSO](/quest/0.22.x/srt-playback-pacing-and-gso.md) - shares `rs/moq-srt/src/srt.rs`
