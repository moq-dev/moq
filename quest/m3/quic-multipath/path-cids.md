# [M] kuic's connection IDs and ack frequency are kept per path

## Goal

`Conn<R>` keeps its local and remote connection IDs per path
(`cids: R::Paths<Cids>`), retires connection IDs by path, and tracks
ACK_FREQUENCY frames by the path they went out on. Only the one-path route is
compiled, so behavior, the wire, and the public API are unchanged, and
`size_of::<Conn<One>>()` stays within `one_path_layout`'s bound.

## Plan

One of three pieces that per-path state split into on 2026-12-06 (maintainer, on
[moq-dev/moq#10787](https://github.com/moq-dev/moq/pull/10787); the path route
landed first in [moq-dev/moq#10967](https://github.com/moq-dev/moq/pull/10967)). It can be built
and reviewed in parallel with
[number spaces](https://github.com/moq-dev/moq/pull/11158); whichever lands
second rebases a few dozen lines (`overhead_1rtt` and its callers,
`datagram.rs`, and the ACK_FREQUENCY arm of `process_payload`). Ack frequency rides here rather than alone,
since it would save little diff for a full measurement and review round.

Lift from PR 9897's head `540565525`, leaving out every `R::many` branch and
the abandoned-path loops, and keep out the hot-path splits
[the protocol](/quest/m3/quic-multipath/core.md) dropped (such as the
`#[inline]`/`#[inline(never)]` ACK-search split in `ack_frequency.rs`):

- `cid_state.rs`: `Cids { local, remote }`, here rather than in
  `multipath.rs`, since both routes use it. `CidState::{lifetime, issued,
  active}` have no one-path caller and stay with the protocol.
- `route.rs`: `Route::path`, first called for `NewIdentifiers` and the
  NEW_CONNECTION_ID frames, and `Paths::iter_mut`, first called by
  `reset_cid_retirement`.
- `spaces.rs`: `Retransmits::retire_cids` keyed by path;
  `Retransmits::forget_path` stays with the protocol. If this lands ahead of
  number spaces, `PacketSpace::overhead_1rtt` takes `cid_len: usize` here
  (keeping `pn: Option<u64>`), since its `&CidQueue` argument becomes an
  `Option`.
- `datagram.rs`: the remote connection IDs as an `Option`, passing
  `rem_cids.map_or(MAX_CID_SIZE, ...)`.
- `ack_frequency.rs`: in-flight frames keyed by path, packet number,
  sequence, and delay, `ack_frequency_received` decoupled from
  `PendingAcks`, and a test that two paths' equal packet numbers don't
  collide. `AckFrequencyState::forget_path` stays with the protocol.
- `connection/mod.rs`: `rem_cids` and `local_cid_state` replaced by `cids`,
  `received_new_cid` and `received_retire_cid` as methods, and the path
  threaded through reset tokens, CID retirement, `PushNewCid`, and the CID
  frames.

Keep two behaviors of `main` that the reference changes for multipath, and
leave them to the protocol: `replace_path` does not call
`register_reset_token`, which would move the stateless reset token to every
new (even unvalidated) address on migration; and `received_new_cid` keeps
no branch for a path without remote connection IDs, so
`CidQueue::new_path` stays with the protocol, since path 0 always starts
with one.

It changes no behavior, so verify it as the path route does: the whole kuic
suite and every drill mutation, `one_path_layout`, and no counted row more
than 1% over the merge-base (`just bench-kuic count`, per `rs/kuic/AGENTS.md`;
hardware counters run before release and in the planned nightly series, not per
PR). The
outside review is a behavior-equivalence review of connection ID issue,
rotation, retirement, stateless reset tokens, and ACK_FREQUENCY.

## Hosts

- linux - acceptance counts instructions under Valgrind
