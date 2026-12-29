---
title: Routing and Federation
description: How relays, CDN tiers, and local relays behind a firewall discover broadcasts and choose paths
---

# Routing and federation

One routing model covers CDN tiers, local relays federating out to a CDN, and applications connected to multiple relays at once. Every node ranks paths in the same order ([Choosing a route](/concept/identity#choosing-a-route)), so a mesh converges without a central coordinator. See [Clustering](/bin/relay/cluster) for `moq-relay` configuration.

## How routing works

- **Forwarding nodes vs endpoints.** Relays (`proxy` enabled) exchange routes to each other's random Node IDs, so losing a peer drops every route through it in one step. Browsers and normal client applications leave `proxy` off and never act as transit.
- **Priority beats cost.** Each relay link has a **priority** (`-128..127`, default `0`) and a **cost** (`>= 1`, default `1`; application-level routes in `moq-net`/`@moq/net` default to cost `0`). A route's priority is the lowest priority of any link along it; its cost is the sum of link costs. Priority always wins over cost, so lower a fallback link's priority to keep it idle until needed.
- **Draining and failure.** A peer that sends `GOAWAY` or goes quiet (on QUIC, also stops acknowledging) for two PING intervals has its routes ranked below healthy alternatives while existing sessions finish or fail over. That cannot detect stalled video while audio or control traffic keeps the session alive: for that, enable [`cluster.standby`](/bin/relay/cluster#failure-detection) on the relay that can choose another path. Only the stalled track moves, resuming at its first missing frame, and it stays on the working route.

## Upstream links

Marking a link `upstream = true` prevents a relay from carrying traffic between two upstreams. An edge relay marks its core links `upstream`; a local relay marks its CDN uplinks `upstream`. Traffic still flows freely between local peers and upstreams, while CDN-to-CDN transit never crosses your local network.

## Applications choose connections

An application can connect to both a local relay and a CDN under one origin and rank them using `origin.with_priority(origin::Priority::from(rank))` (Rust) or `origin.withPriority(rank)` (JS). Give the direct CDN fallback a lower priority than the local relay: when the local relay is available, subscriptions move to it seamlessly (on `moq-lite-07`) so the site pulls only one copy from the CDN.

## Walkthrough: a local cluster behind a firewall

Suppose two local relays (`local-a` and `local-b`) sit behind a firewall with no inbound ports. Local cameras publish to them, and LAN viewers watch both local and CDN broadcasts under `tenant-a`.

### Scoped admission

Each local relay dials out to the CDN. The CDN's auth server admits it as a peer scoped to `tenant-a`:

```json
{ "publish": [""], "subscribe": [""], "root": "tenant-a", "link": "peer" }
```

On `local-a`, mark the CDN link `upstream` and root it at `tenant-a` so paths match on both sides:

```toml
# local-a.toml
[cluster]
connect = [
  { url = "https://cdn-1.example.com/", token = "TENANT_A", upstream = true, root = "tenant-a" },
]
```

One outbound connection carries both directions: local cameras under `tenant-a/` are reachable from the CDN, and CDN broadcasts under `tenant-a/` are reachable locally. Paths outside `tenant-a` stay isolated.

Neither side carries [tunnels](/bin/relay/cluster#tunnels) or [pushes](/bin/relay/cluster#pushes) yet: the grant names no `dial`, `accept`, `push`, or `listen`, and a scoped `connect` entry allows none until it does. Add them only where you want them, and `dial` or `push` only for a side whose word you take: a linked relay says who opened each tunnel and sent each push it passes on, so it can name anyone within those paths.

### Two uplinks, one copy

Add `local-b` with a backup CDN uplink at priority `-1` and a local peer link to `local-a`:

```toml
# local-b.toml
[cluster]
connect = [
  { url = "https://cdn-2.example.com/", token = "TENANT_A", upstream = true, root = "tenant-a", priority = -1 },
  "https://local-a.lan/",
]
```

- **Steady state**: `local-b` pulls CDN broadcasts via `local-a` (priority `0`) instead of its own uplink (priority `-1`), sharing a single copy across the WAN. Because both CDN links are marked `upstream`, CDN traffic never transits between `cdn-1` and `cdn-2` through the LAN.
- **Uplink failure**: if `local-a`'s uplink dies, `local-b`'s backup takes over and `local-a` routes through `local-b`. Subscriptions resume without restarting because the broadcast identity is unchanged.
- **LAN partition**: if the link between `local-a` and `local-b` drops, each still reaches the other's cameras via the CDN, then returns to the cheaper local path once healed.

Run `moq-lite-07` (the default) on every link between local relays so priorities, upstream marks, and publisher identities survive every hop.
