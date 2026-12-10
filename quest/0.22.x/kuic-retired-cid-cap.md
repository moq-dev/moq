# [XS] kuic caps every queued RETIRE_CONNECTION_ID

## Goal

Every path by which kuic queues a retirement of the peer's connection IDs goes through `Retransmits::retire_cids`, so the queue stays within `MAX_PENDING_RETIRED_CIDS` (per path the connection may keep) whatever the peer sends, and a peer that keeps a connection's sends blocked while it migrates and issues connection IDs cannot grow it without bound. No public API or wire change.

## Plan

Found by the outside review of [the path lifecycle](https://github.com/moq-dev/moq/pull/11240) (gemini-4-neon, round 1); pre-existing on `main` on both routes, so left to this quest.

- `Conn::update_rem_cid` (`rs/kuic/src/connection/mod.rs`, run on a migration and on `local_address_changed`) and `received_new_cid`'s server switch to sequence 1 extend `pending.retire_cids` directly, bypassing the cap `retire_cids` enforces. Route both through `Retransmits::retire_cids` with the connection's path count, so going past the cap is the same `CONNECTION_ID_LIMIT_ERROR` every other retirement gets; or, where the retirement is this end's own doing rather than the peer's, show from the code why the queue cannot grow there and say so in a comment.
- Test: a peer that issues connection IDs and migrates repeatedly while this end's sends are blocked (a full congestion window) leaves the queue within the cap, failing on `main`.
- Count with `nix develop --command just bench-kuic count` (a change under `rs/kuic/src/`).

Public API: none. Wire: none.

## Related

- [kuic opens, validates, and abandons extra paths](https://github.com/moq-dev/moq/pull/11240) - where it was found
