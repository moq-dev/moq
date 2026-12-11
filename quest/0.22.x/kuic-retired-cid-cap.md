# [S] kuic caps every queued RETIRE_CONNECTION_ID, once each

## Goal

Every path by which kuic queues a retirement of the peer's connection IDs goes through `Retransmits::retire_cids`, so the queue stays within `MAX_PENDING_RETIRED_CIDS` (per path the connection may keep) whatever the peer sends, holds each `(path, sequence)` at most once so the cap counts distinct retirements, and a peer that keeps a connection's sends blocked while it migrates and issues connection IDs cannot grow it without bound. No public API or wire change.

## Plan

Found by the outside review of [the path lifecycle](https://github.com/moq-dev/moq/pull/11240) (gemini-4-neon, round 1); pre-existing on `main` on both routes, so left to this quest.

- `Conn::update_rem_cid` (`rs/kuic/src/connection/mod.rs`, run on a migration and on `local_address_changed`) and `received_new_cid`'s server switch to sequence 1 extend `pending.retire_cids` directly, bypassing the cap `retire_cids` enforces. Route both through `Retransmits::retire_cids` with the connection's path count, so going past the cap is the same `CONNECTION_ID_LIMIT_ERROR` every other retirement gets; or, where the retirement is this end's own doing rather than the peer's, show from the code why the queue cannot grow there and say so in a comment.
- Queue each retirement once: skip a `(path, sequence)` already queued, in `Retransmits::retire_cids` and at the two `extend` sites above. Each stale NEW_CONNECTION_ID a peer resends queues its retirement again, so under connection ID rotation an honest connection reaches the cap: the round-4 outside review (claude-fable-5-2) saw about 0.1% of honest one-path rotation runs and 0.01% on the many-path route close with `CONNECTION_ID_LIMIT_ERROR("queued too many retired CIDs")`, the queue holding 50 entries for 24 distinct sequences. No shipped host reaches it, as no shipped generator sets a lifetime (`RandomConnectionIdGenerator::set_lifetime` is test and fuzz only, `HashedConnectionIdGenerator` has none), but a host that rotates would.
- Test: a peer that issues connection IDs and migrates repeatedly while this end's sends are blocked (a full congestion window) leaves the queue within the cap, failing on `main`; and a peer that resends NEW_CONNECTION_IDs this end already retired leaves one queued retirement per `(path, sequence)`.
- Once [the path lifecycle](https://github.com/moq-dev/moq/pull/11240) lands, let its hostile fuzz run's honest mode rotate connection IDs (`rs/kuic/src/fuzz/connection/hostile.rs`, which leaves rotation out of honest runs for this), and run it to show honest rotation runs end connected.
- Count with `nix develop --command just bench-kuic count` (a change under `rs/kuic/src/`).

Public API: none. Wire: none.

## Related

- [kuic opens, validates, and abandons extra paths](https://github.com/moq-dev/moq/pull/11240) - where it was found
