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
| `dial`, `accept` | Prefixes where the peer may open and accept [tunnels](#tunnels) here (omitted = none on a scoped peer, all on an unscoped one). |
| `push`, `listen` | Prefixes where the peer may push tracks and [listen for them](#pushes) here (omitted = none on a scoped peer, all on an unscoped one). |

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

Without `secret`, any host on the LAN can join, so those links carry no [tunnels](#tunnels) or [pushes](#pushes). A mesh without it supports up to 256 peers. Past that some pairs may not connect, so set `secret` for a larger one. Set `secret` on untrusted networks, and give it only to relays: whoever holds it is admitted as one. A device that only publishes or watches, such as one running `moq --cluster-lan`, should not have it.

With LAN discovery on, `cluster.node` must be an `https`, `moqt`, `moql`, `wss`, or `tls` URL. Startup fails on any other scheme, and a peer advertising one is skipped, whatever `connect.tls` sets.

## Tunnels

With [`[kixel]`](/bin/relay/config#kixel) enabled (experimental, off by default), a relay also carries 1:1 byte streams between its clients and across the cluster, for traffic that never fans out: HTTP requests, SSH, RPCs. One client accepts at a prefix, another dials a path beneath it, and the longest accepted prefix wins. Of several clients accepting there, one behind a relay that is not draining wins, then the highest `priority`, then the cheapest route. The relay spreads tunnels over the clients that still tie, preferring those it has fewer open to. The relays forward the bytes as sent and never cache them, and a slow reader slows its writer instead of losing data.

- The same goes for 1:1 datagram flows, which carry what already copes with loss, such as a UDP proxy or VPN packets. The relays never resend a datagram, and a slow reader loses the oldest instead of slowing its writer. A flow refused with `NO_CAPACITY` is not offered to another client. A flow only reaches an end that accepts flows, and a connection whose transport carries no datagrams has none.
- A tunnel or flow needs the `dial` and `accept` [grants](/bin/relay/auth#tunnel-rights), which `publish` and `subscribe` never imply.
- A client that has no room for a tunnel refuses it with `NO_CAPACITY`, before it answers. The relay then offers it to the clients that tie with it, bytes and all, up to 16 in total. It tells the dialer `NO_CAPACITY` once none is left, or if the dialer already sent more than the tunnel's [`buffer`](/bin/relay/config#kixel). A dial that names one client's Identity goes nowhere else.
- One `kixel-00-wip` connection carries a peer's MoQ session and its tunnels, each under its own grants. The relay prefers it to every MoQ version, and a peer that does not offer it gets MoQ alone.
- The tunnels on a connection together get the share of one track at default priority, and the flows another. A bulk copy slows broadcasts at that priority without starving them, and yields to those above it.
- A Rust client gets one with [`moq_tokio::Client::with_link`](https://docs.rs/moq-tokio), or `Client::link` for tunnels alone, and opens them with [`kixel_net::stream`](https://docs.rs/kixel-net), or flows with `kixel_net::datagram`. A relay embedded in an application opens and accepts its own through `Cluster::kixel`: `tunnels()` for byte streams, `flows()` for datagrams. Each of these is behind its crate's private `_kixel` feature and exempt from semver: any release may change it.
- The first relay tells whoever accepts what its auth server said of the dialer ([connection metadata](/bin/relay/auth#connection-metadata)), and later relays pass it on. Every relay on the way is believed, so treat it as their report, not as proof.
- A peer's new token is presented on its live connection. A new cost, priority, or address replaces the connection once the new one serves, and tunnels open on the old one get the usual drain grace to end. Removing the peer's entry, or changing what it may exchange, ends them at once. An unscoped `connect` entry may carry them everywhere. A [scoped](#peer-scope) one carries none until `dial` or `accept` names where. Name `dial` only for a peer whose word you take on who is dialing.
- When a peer or client cleanly closes a connection, tunnel bytes that already arrived still reach a slow reader for up to [`drain_timeout`](/bin/relay/config#shutdown). The relay stops following the token once the connection closes, so one that expires or is revoked later does not cut them. The MoQ session on it ends at once.
- Across a [handoff](/bin/relay/config#handoff) where the old and the new relay both enable `[kixel]`, tunnels cross the link between them, so a client that stays on the old relay still reaches peers that moved to the new one, and they it. Otherwise that link carries MoQ alone.
- A connection's bytes in [`/sessions`](/bin/relay/http#get-sessions) include its tunnels, but per-broadcast stats do not count them.

## Pushes

The same `kixel-00-wip` connections also carry tracks from many publishers to one listener, such as logs or viewer feedback going to a collector. The listener claims a prefix, and each track pushed beneath it reaches one listener, picked as a tunnel's acceptor is. The publisher claims and announces nothing, so thousands of short-lived ones add no routes to the cluster.

- A push needs the `push` and `listen` [grants](/bin/relay/auth#push-rights), which no other verb implies. Taking a path away ends the pushes open on it.
- The listener takes or refuses each track before any of its groups are sent. It sets the priority, order, and max delay, and may change them later. The publisher's own priority only breaks ties.
- The listener learns who sends each track as a tunnel's acceptor learns who dials: by the [connection metadata](/bin/relay/auth#connection-metadata) of the first relay, which later relays pass on. In a peer entry, name `push` only for a relay whose word you take on that.
- Relays pass groups on without caching them. Two publishers of the same track stay two pushes, and no subscriber ever sees either. A publisher picks its own Identity and may copy another's, so take two pushes for one publisher only when their metadata also matches and says who it is: two that nothing is known of match too.
- When the listener leaves or its relay drains, the push ends and the publisher pushes again, to whichever listener is closest by then. It picks what to send again.
- A Rust client pushes and listens with [`moq_net::link::push`](https://docs.rs/moq-net), given to its link through `moq_tokio::link::Push`, behind the same private `_kixel` features as tunnels. An embedded relay does so for itself with `Cluster::kixel`'s `push()`.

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
- **Leaf pinning**: add one or more SHA-256 leaf certificate hashes with a peer object's `fingerprints` field. Pins are checked alongside `[connect.tls]` mTLS and CA roots. Rotate by adding the new hash, renewing the leaf, then removing the old hash. An empty list is refused for `cluster.connect` but, from `cluster.api.url`, removes that source's registration of the peer. Any other source that lists the peer (`cluster.connect`, LAN discovery, or an embedder's handle) may still dial it under its own trust policy, so remove those registrations too to stop the peer. Pinned peers use their own ephemeral source port beside a fixed `[connect]` port.

The accepting relay treats an inbound relay as a cluster peer only when its auth grant sets `link` (`peer` or `upstream`). Never set it for a client or a device that is not a relay: it unlocks relay limits, hidden routes, a later drain, and, with `dial` or `push`, carrying tunnels or pushes for others. `--mtls-link` covers every certificate, so give such a device its own rule with `link = "none"`. See [Authentication](/bin/relay/auth#mtls). `moq auth serve` sets `link` for certificates only: for a relay that joins with a token, answer with `link` from [your own auth server](/bin/relay/auth#the-contract). A relay left as a client still carries broadcasts, but one that reaches readers over several such links may reappear for a moment as it ends.

Inspect live outbound peer status and reconnect counts via [`GET /nodes`](/bin/relay/http#get-nodes) on the internal listener.
