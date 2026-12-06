# [M] kuic's connection IDs and ack frequency are kept per path

## Goal

`Conn<R>` keeps its local and remote connection IDs per path
(`cids: R::Paths<Cids>`), retires connection IDs by path, and tracks
ACK_FREQUENCY frames by the path they went out on. Only the one-path route is
compiled, so behavior, the wire, and the public API are unchanged, and
`size_of::<Conn<One>>()` stays within `one_path_layout`'s bound.

## Plan

One of three pieces that per-path state split into on 2026-12-06 (maintainer;
see [the path route](/quest/m3/quic-multipath/path-route.md)). It can be built
and reviewed in parallel with
[number spaces](/quest/m3/quic-multipath/number-spaces.md); whichever lands
second rebases about ten lines. Ack frequency rides here rather than alone,
since it would save little diff for a full measurement and review round.

Lift from PR 9897's head `540565525`, leaving out every `R::many` branch and
the abandoned-path loops, and keep out the hot-path splits
[the protocol](/quest/m3/quic-multipath/core.md) dropped (such as the
`#[inline]`/`#[inline(never)]` ACK-search split in `ack_frequency.rs`):

- `cid_state.rs`: `Cids { local, remote }`, here rather than in
  `multipath.rs`, since both routes use it. `CidState::{lifetime, issued,
  active}` have no one-path caller and stay with the protocol.
- `route.rs`: `Paths::iter_mut`, first called by `reset_cid_retirement`.
- `spaces.rs`: `Retransmits::retire_cids` keyed by path.
- `datagram.rs`: the remote connection IDs as an `Option`.
- `ack_frequency.rs`: in-flight frames keyed by path, packet number,
  sequence, and delay, `ack_frequency_received` decoupled from
  `PendingAcks`, and a test that two paths' equal packet numbers don't
  collide. `AckFrequencyState::forget_path` stays with the protocol.
- `connection/mod.rs`: `rem_cids` and `local_cid_state` replaced by `cids`,
  `received_new_cid` and `received_retire_cid` as methods, and the path
  threaded through reset tokens, CID retirement, `PushNewCid`, and the CID
  frames.

It changes no behavior, so verify it as the path route does: the whole kuic
suite and every drill mutation, `one_path_layout`, and no counted row more
than 1% over the merge-base with hardware counters against A/A copies. The
outside review is a behavior-equivalence review of connection ID issue,
rotation, retirement, stateless reset tokens, and ACK_FREQUENCY.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Required

- [The path route](/quest/m3/quic-multipath/path-route.md) - `Route`, `Paths`, and the path threaded through `Conn`
