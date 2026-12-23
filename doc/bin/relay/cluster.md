---
title: Clustering
description: Connect relays across hosts, regions, and LANs
---

# Clustering

Relays connect to each other to forward announcements and pull subscriptions on demand. A viewer connects to the nearest relay; if the broadcast lives elsewhere, that relay pulls one copy from a peer and caches it for every local viewer. See [Routing and federation](/concept/routing) for the routing model and federation walkthrough.

Relays negotiate `moq-lite-07` by default so publisher identities, route priorities, and upstream marks survive across hops. Routes sharing one [publisher identity](/concept/moq-lite#publisher-identities) fail over mid-group without restarting viewers; independent publishers at the same path switch as restarts ([Redundant ingest](/setup/redundancy)).

## Topology

A relay dials peers from static `connect` entries, a [dynamic peer list](#dynamic-peer-lists), [LAN discovery](#lan-discovery), or embedded `Cluster::connect` calls. One session carries both directions, so only one side of a pair needs to dial.

```toml
# us-west.toml
[cluster]
connect = ["https://us-east.example.com/"]
```

Chain relays (`eu <- us-east <- us-west`) to dedupe long-haul traffic, or mesh them directly for fewer hops. Set `cluster.node` to this relay's own URL so every relay can share one identical peer list without dialing itself.

## Upstream links

Mark links to a higher tier `upstream = true` so a relay never transits traffic between two upstreams (for example, an edge relay connected to two cores, or a local relay connected to two CDN PoPs):

```toml
# edge.toml
[cluster]
connect = [
  { url = "https://core-a.example.com/", upstream = true },
  { url = "https://core-b.example.com/", upstream = true },
]
```

Inbound links can also be marked upstream by the auth server's grant (`"link": "upstream"`).

## Federation

Local relays behind a firewall dial out to a CDN using scoped peer entries (`upstream = true` + `root`), matched with a scoped peer grant on the CDN. See [Walkthrough: a local cluster behind a firewall](/concept/routing#walkthrough-a-local-cluster-behind-a-firewall).

### Peer scope

Dialed peer objects can scope what is exchanged on the link:

| Field | Meaning |
| --- | --- |
| `root` | Local path prefix the peer maps to (match the remote grant's `root`). |
| `import` | Prefixes the peer may publish here (omitted = all; `[]` = none). |
| `export` | Prefixes the peer may read from here (omitted = all; `[]` = none). |
| `mounts` | Read-only subtrees mapped from other local paths. |

### Priority

Set `priority` (`-128..127`, default `0`) on a peer object or `cluster.lan.priority` to rank routes ahead of link cost. Higher wins, and a route takes the lowest priority of any link it crosses, so lower a backup link's priority (e.g. `priority = -1`) to keep it idle until the primary fails.

## TLS links

Inside a data center or uncongested region, use `tls://` to run QMux over TLS/TCP instead of QUIC. Enable `listen.tcp.tls = true` on the core (or dial its `[web.https]` port):

```toml
# core.toml
[listen.tcp]
bind = "[::]:4443"
tls = true

# edge.toml
[cluster]
connect = [{ url = "tls://core-a.internal:4443/", upstream = true }]
```

## Link costs

Price links with `?cost=N` or `{ url, cost }` (integer `>= 1`, default `1`). Route cost is the sum of link costs crossed; lower cost wins within the same priority tier.

```toml
[cluster]
connect = [
  { url = "https://sibling.same-dc/", cost = 1 },
  { url = "https://us-east.example.com/", cost = 10, token = "PEER_JWT" },
]
```

## LAN discovery

Auto-discover and mesh with other `moq-relay` and `moq --cluster-lan` instances on the same local network via mDNS:

```toml
[cluster.lan]
enabled = true
# secret = "/etc/moq/cluster.key"   # Optional 64-hex-char shared key (`openssl rand -hex 32`).
# app = "default"                   # Isolate separate LAN clusters.
# priority = 0
```

Without `secret`, any host on the LAN can join; set `secret` on untrusted networks.

With LAN discovery on, `cluster.node` must be an `https`, `moqt`, `moql`, `wss`, or `tls` URL. Startup fails on any other scheme, and a peer advertising one is skipped, whatever `connect.tls` sets.

## Dynamic peer lists

Point `[cluster.api]` at an HTTP(S) endpoint or local file returning a JSON array of peer URLs or objects. The relay polls (honoring `Cache-Control`) or watches the file and reconciles changes live:

```toml
[cluster]
node = "https://us-west.example.com/"

[cluster.api]
url = "https://api.example.com/cluster/peers"
# root = ["api-ca.pem"]             # Optional private CA.
```

Remote API URLs require HTTPS and do not follow redirects.

## Failure detection

- **Clean close / GOAWAY**: routes demote immediately on `GOAWAY` (such as during a [handoff](/bin/relay/config#handoff) or drain).
- **Silent peer crash or one-way cut**: routes demote to draining after 2 PING intervals of silence (on QUIC, also of not acknowledging the relay, so within 3 of a cut either way) and the session closes at `quic.idle_timeout` (10s default). Set `[limits.peer.quic] ping_interval = "500ms"` to fail over faster on peer links.
- **Stalled route or silent publisher (`standby`)**: opt in with `[cluster] standby = true` (`--cluster-standby`) to watch a second route per active track via header-only metadata subscriptions. If the primary route stalls or the winning publisher stops sending frames while another advances, the relay switches automatically.

## Authentication

Authenticate cluster peers with **mTLS** (recommended) or **JWTs** (`cluster.token`, per-peer `token`, or `?jwt=`).

- **mTLS**: configure a dedicated `[cluster.listen]` port with `root = ["cluster-ca.pem"]` (so the public port never prompts browsers for client certs), give each dialing relay `[connect.tls]` `cert`/`key`, and authorize peers in `moq auth serve` with `--mtls-publish '' --mtls-subscribe '' --mtls-link peer`.
- **JWT**: put a token file in `cluster.token` (auto-reloaded and renewed in band on `moq-lite-07`) or per peer in `connect` / `api.url`.

The accepting relay treats an inbound relay as a cluster peer only when its auth grant sets `link` (`peer` or `upstream`). Never set it for a client or a device that is not a relay: it unlocks relay limits, hidden routes, a later drain, and, with `dial`, carrying tunnels for others. `--mtls-link` covers every certificate, so give such a device its own rule with `link = "none"`. See [Authentication](/bin/relay/auth#mtls). A relay left as a client still carries broadcasts, but one that reaches readers over several such links may reappear for a moment as it ends.

Inspect live outbound peer status and reconnect counts via [`GET /nodes`](/bin/relay/http#get-nodes) on the internal listener.
