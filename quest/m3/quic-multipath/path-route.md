# [L] kuic's one-path route keeps its path state behind the route

## Goal

`Conn<R>` holds its per-path state, other than packet-number spaces,
connection IDs, and ack frequency, in a `Path<R>` behind the route type:
path timers, counters, the congestion and migration state, and the packet
builder's path. The send, receive, timer, and loss paths take the path they
act on (`path: R::Path`). Only the one-path route is compiled, so behavior,
the wire, and the public API are unchanged, and `size_of::<Conn<One>>()`
stays within `one_path_layout`'s bound.

## Plan

The first of three pieces that per-path state split into on 2026-12-06
(maintainer, from an outside analysis of the XL quest): ✅ this piece, then
[number spaces](/quest/m3/quic-multipath/number-spaces.md) and
[connection IDs and ack frequency](/quest/m3/quic-multipath/path-cids.md),
which can be built and reviewed in parallel once this lands, after
[the receive fix](/quest/m3/quic-multipath/frame-drop-glue.md) lands on its
own (rejected: one XL piece; the receive fix plus one XL piece; decided on
[moq-dev/moq#10787](https://github.com/moq-dev/moq/pull/10787)). This order rewrites
about 20 lines twice. Putting the number spaces first would rewrite about 93
`NumberSpace` sites in `connection/mod.rs` twice. Wrapping the fields in
`Path<R>` in one PR and threading the path in another would rewrite 43
signatures twice, so the two stay together here.

Lift from PR 9897's head `540565525`, leaving out every `R::many` branch,
`Promote`, `drop_stale_frames`, `PathMap`, and the abandoned-path ACK loops,
keep out the hot-path splits [the protocol](/quest/m3/quic-multipath/core.md)
dropped (such as the reference's inline/out-of-line split of the
`PathResponses` pops; keep `main`'s `pop_off_path`/`pop_on_path`), and keep
what `main` changed since (the `datagram.rs` rename, the simpler keep-alive
in `arm_keep_alive`/`probe`, and `PathData::delivery`):

- `route.rs`: `Route` (`Path`, `Paths<T>`, `PathState`, `State`, `ZERO`,
  `id`, `data_path`, `choose_data_path`, `state`, `set_local_ip`,
  and `local` returning `Option<IpAddr>` until the protocol widens it), the
  `Paths<P, T>` trait with `OnePath<T>`, `OneState`, and `OnlyPath`. Leave
  `Spaces` to number spaces and `Route::path` and `Paths::iter_mut` to
  connection IDs, whose first callers they are.
- `timer.rs`: `PathTimer` (loss detection, path validation, keep-alive, max
  ACK delay) and its table split out of `Timer`, which keeps 7 variants.
- `stats.rs`: `Counters` and `PathStats::add_counters`. This drops `Stats`'
  credit stats from `Conn`, which `Conn::stats()` always overwrites (about
  88 B). Leave the public `FrameStats` fields to the protocol.
- `paths.rs`: `PathData::window_full`, `Path<R>` (keeping `pto_count: u32`,
  without spaces yet), the `PathState` trait without `take_sent` and its
  `()` impl, and the per-path methods moved out of `connection/mod.rs`
  (`is_open`, `sent_data`, `remove_in_flight`, `on_acked`, `on_heard`,
  `observe_congestion`, `next_timeout`, `stop_timers`). `spurious_loss` and
  `drain_lost` go with number spaces; `is_answering` has no one-path caller
  and goes with the protocol.
- `packet_builder.rs`: `PacketBuilder<P>` carrying its path and reading
  `conn.paths[path]`; `conn.spaces` stays until number spaces.
- `bandwidth_probe.rs`: the probe's path, read through `self.paths[path]`.
- `connection/mod.rs`: the per-path fields replaced by `route`, `paths`, and
  `stats: Counters`, the path threaded through send, receive, timeout, loss,
  keep-alive, and migration, and `received_path_response` as a method.
- Retarget `test/drill/mutations/quic-amplification-full-datagram.patch` and
  `quic-congestion-window-ignored.patch`, and confirm the unpadded client
  Initial and coalesced-CID mutations still apply with `patch --fuzz=0` and
  trip.

Defer what the one-path route never calls to the protocol rather than land
dead code: `Path::is_answering` and the first-PTO resend branch in
`on_loss_detection_timeout`, the only user of `NumberSpace::resend_in_flight`.
The connection's `heard_since_sent` field moves onto `Path<R>`, where
`Path::on_heard` sets it to drive `probe_when_heard`; it is not
`PendingAcks::heard_since_sent()`, which stays with the protocol.

It changes no behavior, so verify that three ways: the whole kuic suite
passes unchanged and every drill mutation still trips, `one_path_layout`
holds, and no counted row is more than 1% over the merge-base, with the
hardware counters read against A/A copies of each side. Watch the inlining
of the split-out `transmit_on`, `handle_datagram`, and `handle_path_timeout`
on the send, receive, handshake, and blocked rows. The outside review is a
behavior-equivalence review: anti-amplification, ECN, migration and
fallback, and the order timers fire in.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Required

- [The receive path inlines `Frame`'s drop again](/quest/m3/quic-multipath/frame-drop-glue.md) - a clean merge-base, so its receive win doesn't hide this piece's cost
