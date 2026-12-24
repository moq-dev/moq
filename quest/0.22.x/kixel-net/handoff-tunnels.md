# [S] Carry kixel tunnels over the handoff link

## Goal

Negotiate `kixel-00-wip` carrying both MoQ (`moq-service`) and `Service::Stream` tunnels on the Linux handoff link (`rs/moq-relay/src/cluster/beside.rs`) when both relays have `[kixel]` enabled, so tunnels cross in both directions during the drain window between a client that stayed on the old relay and peers that moved to the new relay, while falling back to `moq-lite` when either relay has `[kixel]` disabled or predates this change.

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` of [moq-dev/moq#13430](https://github.com/moq-dev/moq/issues/13430)):
- ✅ Negotiate `kixel-00-wip` (`moq-service` + `Service::Stream`) on the single existing handoff link (`rs/moq-relay/src/cluster/beside.rs`) once [moq-service](/quest/0.22.x/kixel-net/moq-service.md) lands, and gate flipping `[kixel]` on by default in [lite-08-and-defaults](/quest/0.23/kixel-net/lite-08-and-defaults.md) on this quest so `[handoff]` users do not hit the tunnel-drop gap (rejected: opening a second handoff socket for tunnels before `moq-service` lands; turning `[kixel]` on by default with the handoff gap still open).

Steps:
- In `rs/moq-relay/src/cluster/beside.rs`, when `[kixel]` is enabled on this relay, offer `kixel_net::ALPN` ahead of the `moq-lite` ALPNs in `qmux::Protocol::Negotiate` (`Beside::Predecessor` connects, `Beside::Successor` accepts). When both relays enable `[kixel]`, negotiate `kixel-00-wip` and attach both the MoQ service and `Service::Stream` tunnels as a cluster peer link (`moq_auth::Link::Peer` with peer tunnel grants, passing `DIAL.metadata` through unchanged). When either relay has `[kixel]` disabled or predates this change, fall back to `moq-lite`.
- Preserve all existing handoff link invariants:
  - Send no `GOAWAY` on the handoff link (`Serving::drain_beside` in `rs/moq-relay/src/shutdown.rs`), so neither relay demotes the other's routes as draining while staying clients rely on them.
  - Keep excluding the old relay's own stats prefix (`Beside::Successor` excluding `stats.prefix` on the link's publisher) so a collector reading through the successor does not pin the old relay's drain.
  - Never delay or fail the upgrade for the handoff link (keep `rs/moq-relay/src/handoff.rs` non-blocking and `Beside::Successor`'s `handshake_timeout = None` bounded by the drain deadline).
  - Hold the handoff link open while any tunnel (or MoQ track) crosses it: have `PeerLink::hold` and `Serving::drain_beside` handle both `moq-lite` and `kixel-00-wip` sessions so `close_idle` waits until accepted sessions have left and the link carries no active tunnels or tracks before closing (or aborts at the drain deadline).
- Update `doc/bin/relay/cluster.md` to remove the tunnel-handoff limitation caveat (added in [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303)) and state that tunnels cross the handoff link when both relays enable `[kixel]`.
- Add end-to-end Linux handoff tests in `rs/moq-relay/tests/integration/handoff.rs` (and unit coverage in `rs/moq-relay/src/cluster/beside/test.rs`):
  - With `[kixel]` enabled on old, new, and a cluster peer that moves to the new relay on `GOAWAY`, keep a tunnel client on the old relay and verify tunnels succeed in both directions (staying client -> moved peer, and moved peer -> staying client) across the handoff link during the drain window, that the handoff link stays open while a tunnel crosses it, and that the old relay drains cleanly with zero forced closes once staying clients leave.
  - Verify `moq-lite` fallback in both mixed configurations (old `[kixel]` off / new on, and old on / new off) without failing or delaying the handoff.
- Run `just check` and the Linux handoff integration tests (`rs/moq-relay/tests/integration/handoff.rs`).

Public API: none. Wire: none (negotiates unpublished `kixel-00-wip` over the internal handoff Unix socket when both relays enable `[kixel]`).

## Hosts

- linux - handoff is Linux-only

## Required

- [Run hop-by-hop MoQ as a kixel-00-wip service on opt-in 0.22.x relays](/quest/0.22.x/kixel-net/moq-service.md) - carries MoQ and `Service::Stream` tunnels over one `kixel-00-wip` link (built on `unicast-stream.md`, still open in [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303), which adds `rs/moq-relay/src/cluster/tunnels.rs` and the `doc/bin/relay/cluster.md` caveat)

## Related

- [Add moq-lite-08-wip and enable kixel-00-wip by default](/quest/0.23/kixel-net/lite-08-and-defaults.md) - requires this quest before flipping `[kixel]` on by default

## Closes

- [#13430](https://github.com/moq-dev/moq/issues/13430)
