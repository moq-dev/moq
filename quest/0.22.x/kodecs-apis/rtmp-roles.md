# [M] Adopt kodecs-rtmp's role-based server and client API

## Goal

`moq-rtmp` runs on `kodecs-rtmp`'s redesigned role-based server and client API, deleting `rs/moq-rtmp/src/session.rs` and migrating tests off the removed `chunk_io`, `messages`, and `handshake` modules, with no change to `moq-rtmp`'s public API or RTMP wire behavior.

Non-goals: new RTMP features, public API changes, or duplicating [Take kodecs-rtmp events without names](/quest/0.22.x/oss-scan/rtmp-names-bump.md).

## Plan

Per [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) (`quest/m2/kodecs-rtmp/` upstream), `kodecs-rtmp` replaces the 0.4 typestate sessions with a server and client that hand off to a publisher or player role and makes `chunk_io`, `messages`, and `handshake` private in one breaking release.

- Bump `kodecs-rtmp` in `Cargo.toml`, `Cargo.lock`, and `rs/Cargo.nix`.
- Delete `rs/moq-rtmp/src/session.rs` (358 lines erasing the 0.4 typestates and wrapping `kio`'s monotonic clock) and update `rs/moq-rtmp/src/{lib,server,dial,metadata,fuzz}.rs` onto the new role-based server and client APIs following `kodecs-rtmp`'s `MIGRATE.md`.
- Keep `kio`'s monotonic clock driving timestamps (do not regress simulated-clock tests).
- Update `rs/moq-rtmp/src/server.rs`, `rs/moq-rtmp/src/dial/test.rs`, and `rs/moq-rtmp/src/metadata.rs` tests that currently import `kodecs_rtmp::{chunk_io, messages, handshake}`: use the new client role where tests exercise `moq-rtmp` behavior, and drop tests whose low-level protocol cases moved into `kodecs-rtmp` itself.
- Verify no `kodecs_rtmp` types leak into `moq-rtmp`'s public API, and run `cargo test -p moq-rtmp` plus RTMP interop tests.

Public API: none. Wire: none.

## Waiting

- moq-dev/kodecs: a `kodecs-rtmp` release ships the role-based server and client API and deletes the 0.4 session types. Check: `quest/m2/kodecs-rtmp/` is gone from `moq-dev/kodecs`'s `main`, and crates.io lists that release.

## Related

- [moq-dev/moq#13220](https://github.com/moq-dev/moq/issues/13220) - tracking issue for adopting redesigned kodecs APIs
- [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) - upstream API redesign plan
- [Take kodecs-rtmp events without names](/quest/0.22.x/oss-scan/rtmp-names-bump.md) - earlier `kodecs-rtmp` break for per-message names and exact metadata
