# [M] Outbound local-cluster federation

## Goal

Prove that outbound federation does not duplicate demand and stays bounded
under churn. A client that keeps its CDN session while consuming over a better
local connection leaves no unused duplicate subscription at the CDN.
Origins/broadcasts and peers/readers stay bounded under reconnect and uplink
churn. No bespoke federation router.

## Plan

[moq-dev/moq#10839](https://github.com/moq-dev/moq/pull/10839) shipped
the federation config (per-peer `priority`, `root`, `mounts`, `import`,
`export`, and `cluster.lan.priority`) and a cluster link that leaves a
broadcast outside the peer's grant off the link instead of closing its
session. It also shipped controlled-time tests in
`rs/moq-relay/tests/integration/federation.rs` and the
`doc/bin/relay/cluster.md` federation section. The maintainer deferred the
two items below to this quest
([decision](https://github.com/moq-dev/moq/pull/10839#issuecomment-7468791123)):

- A client may retain a CDN session while consuming over a better authorized
  local connection, with no unused duplicate media demand. Prove it with a
  test that counts the CDN's subscriptions for the track, not only the route
  the client picks. This needs a way to count a relay's subscriptions per
  track.
- Measure origins/broadcasts and peers/readers independently under reconnect
  and uplink churn, reusing the route-layer fixtures and the federation
  tests' `sim::Net` setup, and run them in CI.

Public API: report any peer configuration or admission change. Wire: the
lite-07 draft's Claims and Routing as they ship; any change requires draft
and Rust/JS parity. Run `just check`, `just test interop --all`, and `just drafts check`.

## Related

- [Routing guide](/quest/m3/routing-guide.md) - runnable operator setup after integration
