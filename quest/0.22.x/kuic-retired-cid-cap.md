# [S] kuic caps every queued RETIRE_CONNECTION_ID, once each, and drops a retired NEW_CONNECTION_ID

## Goal

Every path by which kuic queues a retirement of the peer's connection IDs goes through `Retransmits::retire_cids`, so the queue stays within `MAX_PENDING_RETIRED_CIDS` (per path the connection may keep) whatever the peer sends, holds each `(path, sequence)` at most once so the cap counts distinct retirements, and a peer that keeps a connection's sends blocked while it migrates and issues connection IDs cannot grow it without bound. The queued NEW_CONNECTION_ID frames stay within the peer's limit per path too. No public API or wire change.

## Plan

Found by the outside review of [the path lifecycle](https://github.com/moq-dev/moq/pull/11240) (gemini-4-neon, round 1); pre-existing on `main` on both routes, so left to this quest.

- `Conn::update_rem_cid` (`rs/kuic/src/connection/mod.rs`, run on a migration and on `local_address_changed`) and `received_new_cid`'s server switch to sequence 1 extend `pending.retire_cids` directly, bypassing the cap `retire_cids` enforces. Route both through `Retransmits::retire_cids` with the connection's path count, so going past the cap is the same `CONNECTION_ID_LIMIT_ERROR` every other retirement gets; or, where the retirement is this end's own doing rather than the peer's, show from the code why the queue cannot grow there and say so in a comment.
- Queue each retirement once: skip a `(path, sequence)` already queued, in `Retransmits::retire_cids` and at the two `extend` sites above. Each stale NEW_CONNECTION_ID a peer resends queues its retirement again, so under connection ID rotation an honest connection reaches the cap: the round-4 outside review (claude-fable-5-2) saw about 0.1% of honest one-path rotation runs and 0.01% on the many-path route close with `CONNECTION_ID_LIMIT_ERROR("queued too many retired CIDs")`, the queue holding 50 entries for 24 distinct sequences. No shipped host reaches it, as no shipped generator sets a lifetime (`RandomConnectionIdGenerator::set_lifetime` is test and fuzz only, `HashedConnectionIdGenerator` has none), but a host that rotates would.
- Drop the queued NEW_CONNECTION_ID for a retired `(path, sequence)`: in `received_retire_cid` (`rs/kuic/src/connection/mod.rs`), remove the pending frame of the sequence the peer retires, which bounds the queue at the peer's limit per path. A peer that never acknowledges can retire connection IDs by guessed sequence before they are sent: `on_cid_retirement` accepts any issued sequence, `received_retire_cid` asks for a replacement, and `handle_other` queues it, so nothing drops a frame whose sequence was retired. The round-5 outside review (claude-fable-5-2) forged 400 packets 1 ms apart, each retiring every ID but the one in use, the client never reading: the queue grew 4 a packet once the window filled, to 972 at round 400, identically at `f46625aac` on one path and to 968 on the many-path route at a limit of four.
- Test: a peer that issues connection IDs and migrates repeatedly while this end's sends are blocked (a full congestion window) leaves the queue within the cap, failing on `main`; and a peer that resends NEW_CONNECTION_IDs this end already retired leaves one queued retirement per `(path, sequence)`; and a peer that retires connection IDs before they are sent, never acknowledging, leaves the queued NEW_CONNECTION_ID frames within its limit per path, failing on `main`.
- Once [the path lifecycle](https://github.com/moq-dev/moq/pull/11240) lands, drop its README's two exceptions to the bound (`rs/kuic/README.md`, the Multipath section), and let its hostile fuzz run's honest mode rotate connection IDs (`rs/kuic/src/fuzz/connection/hostile.rs`, which leaves rotation out of honest runs for this), and run it to show honest rotation runs end connected.
- Count with `nix develop --command just bench-kuic count` (a change under `rs/kuic/src/`).

Public API: none. Wire: none.

## Related

- [kuic opens, validates, and abandons extra paths](https://github.com/moq-dev/moq/pull/11240) - where it was found
