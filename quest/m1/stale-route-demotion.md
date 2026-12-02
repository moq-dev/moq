# [M] Demote routes on stale sessions and expose draining

## Goal

A session whose liveness turns `Stale` automatically demotes its
routes using the existing reversible `draining` rank, and restores them when
the session returns to `Live`, without closing the session or changing the
wire protocol or `moq-auth`.

- On `lite-07`, a stale peer link marks routes learned through that link
  draining across the mesh and clears the mark when it recovers, without
  emitting `Msg::Drain`.
- On `lite-05/06` and `moq-transport`, routes learned from a stale session
  flip `draining` on and off live, following the same path as `going_away`.
- `moq_net::origin::RouteInfo` exposes `pub fn draining(&self) -> bool`
  (mirrored on `@moq/net`'s `RouteInfo`), so downstream callers can ignore a
  stalled-only peer or surface draining routes in status without per-session
  liveness plumbing.
- Every session that can probe demotes its routes when stale, publishers and
  local clients included; a demoted route still serves when it is the only
  one. `moq-relay`'s `[limits.peer.quic] ping_interval` tightens the probe,
  and so the stale threshold, on peer and dialed links only.

## Plan

Decided 2026-12-01 (maintainer, `/quest-run` after `/quest-advice`; reverses
the 2026-11-26 choice not to force probing on local clients):

- ✅ Route demotion applies to every session that can probe, publishers and
  local clients included, and a demoted route still serves when it is the
  only one (rejected: probing only peer and dialed links, opted in through
  `keep_alive` config). Liveness comes from liveness knobs
  ([moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130)), which derives `Stale` from `idle_timeout` and
  `ping_interval` for every session that can probe (QUIC, and QMux drafts 01
  and later with an idle timeout or PING interval; never `qmux-00`) and deletes the soft/hard keep-alive
  surface.
- ✅ This quest builds on that one:
  [moq-dev/moq#9838](https://github.com/moq-dev/moq/pull/9838) rebases on it,
  reverts its keep-alive half (`[quic] keep_alive_soft`/`keep_alive_hard`,
  `[limits.peer.quic] keep_alive_soft`/`keep_alive_hard`,
  `quic::keep_alive()`, `Resolved::keep_alive`,
  `Resolved::qmux_idle_timeout()`, `server::Request::with_keep_alive`, the
  relay's startup cross-checks, the raised QMux idle timeout and WebSocket
  heartbeat, and the unprobed qmux-00 path), and adds `moq-relay`'s
  `[limits.peer.quic] ping_interval`, feeding `kuic::Limits.ping_interval`
  on accepted peer sessions (`limits::Quic::limits`) and dialed links
  (`limits::Quic::dial`). The drill sets `ping_interval = "500ms"`.

Decided 2026-11-26 (maintainer, /quest-plan via kixel-ai/kixel.ai):

- ✅ Demote stale sessions automatically inside `moq-net` using the existing
  reversible `draining` rank, replacing `Grant::cost` and `Lease::update` live
  repricing (rejected: keeping `Grant::cost` in
  [moq-dev/moq#9696](https://github.com/moq-dev/moq/pull/9696); adding a local
  `Session::price()` handle plus a `moq-relay::Admission` session handle).
  `Offer.draining` (`DRAINING = 0x2`) already propagates across multi-hop
  `lite-07` meshes and is Agda-verified convergent; it recovers cleanly on
  `Live`, outranks all priorities and costs (including multi-hop and
  two-uplink paths) without a `STALE_COST` sentinel, and needs zero wire or
  `moq-auth` changes.
- ✅ On `lite-07` (`rs/moq-net/src/route/relay.rs`), track a per-link
  reversible `stale: bool` on `Peer` feeding `Offer.draining`
  (`peer.draining || peer.stale`) in `Here::arrive` and dynamically during
  route ranking and `restate` (storing only the peer-advertised draining bit on
  `Claim::adopted` so `Live` recovery clears local staleness without waiting
  for a re-announcement), without sending
  `Msg::Drain { node }` (rejected: emitting `Msg::Drain`, which permanently
  poisons all paths through `node` for GOAWAY).
- ✅ On `lite-05/06` (`rs/moq-net/src/lite/subscriber.rs`) and `moq-transport`
  (`rs/moq-net/src/ietf/subscriber.rs`), live-update the existing `draining`
  flag on routes learned from the session on `Stale`/`Live` (reversible on
  `Live` while `going_away` is unset).
- ✅ Expose `pub fn draining(&self) -> bool` on `moq_net::origin::RouteInfo`
  and its `@moq/net` `RouteInfo` counterpart per Cross-Package Sync (rejected:
  keeping `RouteInfo.draining` crate-private).
- Superseded 2026-12-01 (above): exposing `keep_alive` (`soft`, `hard`)
  config on `moq_tokio::quic::Config` and `moq-relay`'s `[limits.peer.quic]`.
- ✅ m1, since all changes are additive.

Guidance:

- `lite-07` (`rs/moq-net/src/route/relay.rs`): add a reversible `stale: bool`
  field beside `draining: bool` on `Peer`. Pass `peer.draining || peer.stale`
  into `Here::arrive`, and keep local staleness out of the persisted bit inside
  `Claim::adopted`: store only the peer-advertised draining bit on the adopted
  claim and apply the peer's current `peer.draining || peer.stale` dynamically
  when ranking or restating (`restate` and local ways), so returning to `Live`
  clears demotion without waiting for another announcement. Re-select affected
  origins and restate affected local claims when `stale` changes; keep
  `Msg::Drain { node }` exclusive to GOAWAY. A peer that also sent GOAWAY stays
  draining even if its liveness returns to `Live`.
- `lite-05/06`, `moq-transport`, and JS `lite-07`: drive
  `route.draining = going_away || stale` on liveness changes in
  `rs/moq-net/src/lite/subscriber.rs` and `rs/moq-net/src/ietf/subscriber.rs`,
  and mirror the reversible `draining` update in `@moq/net`
  (`js/net/src/lite/subscriber.ts`, `js/net/src/lite/routed.ts` including JS
  `lite-07` multi-session route ranking, and `js/net/src/ietf/subscriber.ts`).
- `RouteInfo::draining`: add `pub fn draining(&self) -> bool` on
  `moq_net::origin::RouteInfo` (`rs/moq-net/src/model/origin.rs`) and
  `readonly draining: boolean` on `RouteInfo` in `js/net/src/hop.ts` (included
  by `routeInfo` and no longer stripped in `js/net/src/origin.ts`). Deliver
  `draining` transitions to ordinary `origin.routes()` readers (updating
  `draining_is_invisible_to_readers`), while keeping wire forwarding unchanged
  for older protocols (`lite-05/06` and `moq-transport` still advertise real
  cost without a draining flag; only `lite-07` carries `DRAINING`).
- `moq-relay` config: add `ping_interval` to `[limits.peer.quic]`
  (`rs/moq-relay/src/limits.rs` `Quic`, its `limits()` and `dial()`), unset by
  default so peer links probe at the `[quic]` cadence, and document it in
  `doc/bin/relay/config.md`.
- Test multi-hop `lite-07` demotion, recovery to `Live`, and coexistence with
  GOAWAY; `lite-05/06` and `moq-transport` route re-ranking and recovery;
  `origin.routes()` observing `RouteInfo::draining()` transitions in Rust and
  JS; and `moq-relay` config merging and drill coverage for peer-link probing with `ping_interval = "500ms"`.

## Related

- [Cluster routing](/quest/m3/cluster-routing/README.md) - multi-hop `lite-07` route propagation and draining convergence
- [Route health](/quest/m3/route-health/README.md) - per-track failover complementary to session-wide stale demotion
