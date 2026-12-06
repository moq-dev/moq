# [M] Outbound local-cluster federation

## Goal

A local relay behind an inbound firewall dials a CDN relay and exchanges all
authorized broadcast claims and demanded media in both directions. Local
paths and CDN paths use the shared priority/cost rules, including a local
cluster with two uplinks, partition, and healing. No bespoke federation router.

## Plan

What landed in [moq-dev/moq#10839](https://github.com/moq-dev/moq/pull/10839):
per-peer `priority`, `root`, `mounts`, `import`, and `export` on dialed peers,
`cluster.lan.priority`, a cluster link that withholds a broadcast outside the
peer's grant instead of closing its session, controlled-time federation tests
in `rs/moq-relay/tests/integration/federation.rs` (both directions over one
outbound session, two uplinks without CDN transit, partition and healing,
overlapping grants and link scopes, the one-copy priority recipe with
failover, a dead uplink through a peer, nested scoped federation, a move
between claims of one Instance, and a restart under a new Instance), and the
`doc/bin/relay/cluster.md` federation section.

Remaining, from the reopened 2026-11-15 Plan:

- A client may retain a CDN session while consuming over a better authorized
  local connection, with no unused duplicate media demand. Prove it with a
  test that counts the CDN's subscriptions for the track, not only the route
  the client picks.
- Measure origins/broadcasts and peers/readers independently under reconnect
  and uplink churn, reusing route-layer fixtures, and run them in CI.

Public API: report any peer configuration or admission change. Wire: the
lite-07 draft's Claims and Routing as they ship; any change requires draft
and Rust/JS parity. Run `just check`, `just test interop --all`, and `just drafts check`.

## Related

- [Routing guide](/quest/m3/routing-guide.md) - runnable operator setup after integration
