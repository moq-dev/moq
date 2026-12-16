---
title: Clustering
description: Connect relays across hosts and regions
---

# Clustering

Relays connect to each other and forward announcements and subscriptions. A
viewer talks to the nearest relay; if the broadcast lives elsewhere, that relay
pulls it from a peer and caches it, so the second viewer in a region costs no
upstream bandwidth.

Each broadcast carries the list of relays it passed through. That hop list
catches loops and picks the shortest route, and every relay breaks ties the
same way so the cluster converges instead of flapping. Both wire protocols
carry it: natively on moq-lite up to moq-lite-06, and via the
[cluster extension](/draft/moq-cluster) on moq-transport.

moq-lite-07 carries the list once per relay instead of once per
broadcast. Each relay declares a random [Node ID](#identity) and announces its
publishers' broadcasts as its own claims, and other relays keep one route to
each node, which all of that node's claims share. The route names each relay it
crossed and the session it crossed on, and a relay never uses one that names
itself. A relay that loses a session names it to its neighbours, so every route
through it is dropped at once. There is no hold: a claim left with no route
shows as unavailable for 800 ms, the time a reroute across the longest path
(32 hops of 25 ms) takes to settle, and then it is withdrawn.
The first relay a request reaches picks the claim that serves it by its own
costs ([Link costs](#link-costs)) and names its node on the request, so later
hops follow their own route to that node instead of picking again. A relay running both
versions translates: a moq-lite-06 peer's routes enter the route layer as the
relay's own claims, keeping their hop list, which lite-07 carries alongside
them. A lite-07 route reaches a moq-lite-06 peer as that hop list followed by
its origin node. A relay drops a route whose hop list names it, by its hop or
its Node ID, since that is one of its claims coming back, so a
rolling upgrade's mix of versions ends a withdrawn broadcast everywhere.

Relays negotiate moq-lite-07 by default, falling back to older versions with
peers that predate it. `listen.version` and `connect.version` replace the
default list rather than adding to it, so a relay that sets either keeps
moq-lite-07 only by listing it. A list that names the retired
`moq-lite-07-wip` no longer loads: replace it with `moq-lite-07`, keeping
`moq-lite-06` while older relays remain. The work-in-progress
`moq-lite-08-wip` is negotiated only where both lists name it, and its wire can
change between builds, so name it only on relays built from the same source.

A track from a moq-transport publisher keeps its Object IDs, object properties,
and END\_OF\_GROUP status objects across a moq-lite-07 link between `moq-relay`
instances via an internal relay bridge. Over an
older moq-lite link they are lost: a moq-transport subscriber behind it sees
consecutive objects with no properties.

When a moq-lite-04 or later peer withdraws a broadcast, the routes relayed
through it go with it at once. A change of best route is announced after
300 ms, so stale paths are retracted once instead of advertised in turn;
requests follow the new best route immediately. For 2 s after a relay retracts
a broadcast, it holds back a worse path to the same publisher that a peer still
hunting offers, instead of announcing the broadcast again.

Routes carrying the same [identity](/concept/moq-lite#publisher-identities)
serve one stream. When the route serving it dies, withdraws, or is beaten by
a cheaper one of that identity, or a higher epoch of it, each subscription
continues on the new route from the first frame its readers lack, so they see
every frame once. A publisher whose groups restart, such as an encoder
restarting from group 0, publishes under a new identity, which replaces the
old broadcast instead of resuming it; the RTMP, SRT, and WHIP ingests mint one
per connection. Among identities every relay ranks routes in [one
order](/concept/identity#choosing-a-route), ending in a hash of the path with
the identity, so on moq-lite 07 the relays of a mesh agree on each path's
stream and a pool's paths spread over its hosts. Seamless failover needs
moq-lite 07 on every link the route crosses. Over moq-lite 06 and older, or
moq-transport, the receiving relay mints an identity per announcement, so
failover onto such a route is announced as a restart. Viewers re-request on a restart, and a relay drops its
copy of the old stream, including every path beneath a prefix claim when one
of them moves to another worker.

Failover routes must carry copies of one publisher's broadcast. Independent
importers use distinct identities and switch as a restart, even when fed one stream.
See [Redundant ingest](/setup/redundancy) to choose between publisher switching,
subscriber selection, and several routes to one publisher.
A source whose track differs in any property, such as timescale, max age,
publisher priority, compression, or refresh, is refused for that track. A
moq-transport link records its draft in the track's properties and carries
refresh only as on or off, so a route crossing one does not fail over to or from
a route that does not.

A route whose original publisher (its first hop) changes under the same identity
is updated in place, so the broadcast never briefly vanishes downstream, and
subscriptions in flight carry on through it. Under another identity that is
another stream, so it restarts.

## Topology

A relay dials peers from `connect`, [`api.url`](#dynamic-peer-lists), embedded
`Cluster::connect` registrations or [LAN discovery](#lan-discovery). It never
dials a URL learned from an announcement.

```toml
# us-west.toml
[cluster]
connect = ["https://us-east.example.com/"]
```

A peer URL whose scheme the relay can't dial (such as `ftp://`, or `wss://`
with WebSocket turned off) fails startup, naming the peer. One served later by
`api.url` or LAN discovery is logged once and skipped instead of redialed.

A chain (`eu-west <- us-east <- us-west`) dedupes fetches through the middle;
a full mesh trades that for one fewer hop. Mix shapes as your traffic demands.

For a full mesh, list every other relay, or serve the list from `api.url`.
A session carries both directions, so one dial per pair is enough; listing a
pair on both sides opens a redundant second session.

`cluster.max_hops` is a legacy setting: it bounds the hop path that
moq-lite-03 through moq-lite-06 carry, and moq-transport drafts 18 through 22
when the MoQ Cluster extension is negotiated, and it leaves with moq-lite-06.
A moq-lite-07 route crosses at most 32 nodes whatever this is set to: it
does not hunt for paths, so a lower cap would only hide a short path behind a
cheaper long one. In a mesh that mixes the two, a moq-lite-07 route that
crossed in from moq-lite-06 still carries the moq-lite-06 chain: a relay drops
the route when that chain plus the route's publisher is longer than
`max_hops`.

On those older versions it bounds the hop path this relay accepts or forwards,
from 1 to 32, with 32 as the default. Set it near the mesh's diameter after any
single link or node failure, plus a margin, to cut off long detours during
withdrawal path hunting. Count the publisher's hop too. A cap below that
diameter can partition the mesh; a lower cap only drops longer paths and
preserves route selection among the remaining paths. A peer hears the best
route with room for this relay's hop, even when a cheaper route at the cap
serves locally.

```toml
[cluster]
max_hops = 6
```

The same setting is `--cluster-max-hops` or `MOQ_CLUSTER_MAX_HOPS`. A forwarded
path counts this relay's own hop even when its peer appends it on receipt.
Versions before moq-lite-03 and peers without hop paths hide their depth, which
this setting cannot bound.

## Upstream links

Mark a link `upstream` and this relay never offers it a route learned on
another upstream link. Everything else still transits, and clients still see
every route the relay knows. An edge marks its region's cores upstream, so it
reaches every core and every core reaches its clients, but it never carries
traffic from one core to another. A drone marks its CDN uplink upstream, so its
mesh reaches the CDN and the CDN reaches the mesh, but the drone never carries
traffic between CDN relays.

```toml
# edge.toml
[cluster]
connect = [
  { url = "https://core-a.example.com/", upstream = true },
  { url = "https://core-b.example.com/", upstream = true },
]
```

The mark belongs to the link, whichever side dialed: a dialed peer is upstream
when its `connect` entry says so, and a peer that dials in when its
[grant](/bin/relay/auth#the-contract) sets `"link": "upstream"` (with
`"peer": true` for relays before 0.22). `moq auth serve --mtls-link upstream` grants that to
every certificate, so use it only where cores are the only relays dialing in
with mTLS: on a hub that leaf relays dial into, it marks every leaf upstream
and the hub stops forwarding between them. A relay that predates the mark treats every link as
transit, so a cluster migrates one region at a time. There are no roles and no
topology check; whatever generates the peer list applies the layout's rules.

## Federation

A local cluster behind a firewall joins a CDN by dialing out: the CDN never
dials in. Each local relay lists its CDN uplinks in `connect`, marked
`upstream`, and its local peers as ordinary links. One outbound session
carries both directions: the CDN reaches every local broadcast its grant
covers, and the local relays reach every CDN broadcast it covers.

```toml
# local-a.toml: the primary uplink
[cluster]
connect = [
  { url = "https://cdn-1.example.com/", token = "TENANT_A", upstream = true, root = "tenant-a" },
]

# local-b.toml: a backup uplink, ranked below the local peers
[cluster]
connect = [
  { url = "https://cdn-2.example.com/", token = "TENANT_A", upstream = true, root = "tenant-a", priority = -1 },
  "https://local-a.lan/",
]
```

The CDN admits each local relay with a [grant](/bin/relay/auth#the-contract)
that sets `"link": "peer"` and confines it to part of the tree, such as
`"root": "tenant-a"`. A link confined that way carries claims, never routes:
the CDN relay announces each claim it takes under its own identity, with a
chain naming every relay that passed it across a grant, and refuses a claim
whose chain already names it, so nested federation (a relay scoped behind a
scoped local relay) never loops. A broadcast outside the grant stays where it
is; the link carries the rest.

Every relay forwards what it learns from one peer to the others, so CDN
content reaches a local relay whose own uplink died through a local peer, and
its broadcasts leave the same way. The `upstream` mark keeps the CDN's own
traffic off the local network: nothing learned over one uplink goes out
another, so two CDN relays never reach each other through the local cluster.
Only moq-lite-07 carries the `upstream` mark and link [priority](#priority)
across a relay: a moq-lite-06 or moq-transport link between local relays
drops both, so CDN traffic may transit the local network and the backup
uplink's lower priority is lost. Run moq-lite-07 on every link between
local relays that share uplinks.

### Peer scope

A dialed peer's object can scope the link from this relay's side, as a grant
scopes a peer that dials in:

| Field | Meaning |
| --- | --- |
| `root` | The local path the link is rooted at: the peer's `x` is this relay's `root/x`. Match it to the CDN grant's root so paths line up on both sides. |
| `import` | Prefixes, relative to `root`, the peer may publish here. Absent takes everything. |
| `export` | Prefixes, relative to `root`, the peer may read from here. Absent offers everything. |
| `mounts` | Subtrees the peer reads from elsewhere: each path, relative to `root`, resolves at the absolute local path it maps to. Read-only. |

`import = []` or `export = []` makes the link one-way; a link that does
neither is refused. A scoped link carries claims alone, like a scoped grant.
A scope that names an invalid path, or mounts the origin refuses, fails
startup, or rejects the whole [`api.url`](#dynamic-peer-lists) list.

### Priority

`priority`, from -128 to 127 (default 0), ranks the routes learned on a link
before their cost: the higher wins, so a strictly cheaper route on a
lower-priority link still loses. A route ranks by the lowest priority on its
path, so raising a link above the ones before it gains nothing: lower the
fallback instead. `cluster.lan.priority` (`--cluster-lan-priority`) ranks
links to [LAN](#lan-discovery) peers the same way.

That gives each CDN broadcast one copy into the local network. In the example
above, `local-b` reaches a CDN broadcast through `local-a` at priority 0 rather
than over its own uplink at -1, even when that uplink is cheaper, so both
local relays share the copy crossing `local-a`'s uplink. When that uplink
dies, `local-b` fails over to its own, and `local-a` reaches the CDN through
`local-b`. Several local relays with uplinks at one priority each pull their
own copy over their own uplink, the cheapest first.

A client connected to both the CDN and a local relay ranks its sessions the
same way: feed both sessions into one origin, give the CDN session's handle
(`origin::Producer::with_priority` in Rust) a priority below every link on
the local relay's path to the CDN, and keep it as a fallback. Its reads of a
CDN broadcast move onto the local relay without a restart once that session
is up, since both reach the same stream, so the CDN serves each track once,
to the local relay, and holds no unused subscription for the client.

While a mesh mixes versions, a peer or upstream link that negotiates a version
older than moq-lite-07 ranks one step below its `priority` (a positive one
counts as 0), so a route through an older relay ranks below any moq-lite-07
path at the same priority while the older links keep their order. Every path
behind such a link drops with it, so while the CDN is older than moq-lite-07,
rank a client's CDN fallback one step lower too (-2 rather than -1).

Two uplinks from one local relay to two CDN relays are two claims of one
stream there, so a CDN reader moves to the other claim without a restart
when one uplink is lost. A local relay that restarts is a new stream, which
CDN readers request again.

## TLS links

A link inside a region is rarely congested, so it can skip QUIC: a `tls://`
peer URL dials qmux over TLS on TCP, verified with the same `connect.tls`
settings as any other dial. The accepting relay serves it from its TCP
listener with TLS on, or from its HTTPS listener, which serves `tls://` with
the listen certificate. Both apply the same client-certificate policy as the
QUIC listener, so a peer on them authenticates with its `connect.tls`
certificate against `listen.tls.root`, or with a token (`cluster.token`,
`token`, or `?jwt=`).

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

Add `?cost=N` to a peer URL to route by price instead of hop count. An unpriced
link costs 1, which reproduces plain hop counting, and 1 is also the minimum: a
cost of 0 is refused. Each relay adds the price of the link an announcement
arrived on before forwarding it, so a route's cost is the sum of what it
crossed.

Routing prefers the longest covering prefix, then a fully identified hop list
over one holding an anonymous hop (0), then the lowest cost, then the shortest
hop list. Remaining ties hash the requested path with the publisher's
identity, so equal-cost advertisers of one prefix, such as a transcode pool,
split its paths, and every relay picks the same one for a given path. Relays
agree on that hash only where moq-lite-07 carries the identity. A route
learned over an older version, and held as no moq-lite-07 claim, is not
hashed, since the relay minted its identity on receipt: the route already in
use keeps the tie. A publisher connected straight to the
relay is not hashed at its own path: its newest session wins, so a publisher
that restarts takes over from its lingering old session at once.

moq-lite-07 keeps its hop list on the route to a relay, not on each
broadcast, so both hop-list steps drop out: the first relay ranks the claims
covering a path the same way otherwise, and breaks remaining ties with the
draft's [Rendezvous Hash](/draft/moq-lite#resolution) of the path and the
claim's identity, then by node. Later hops follow their own route to the node
it picked. Routes learned over an older version rank as above.

```toml
[cluster]
connect = ["https://sibling.same-dc/?cost=1", "https://us-east.example.com/?cost=10"]
```

The same policy reads as an object, the only form that accepts `token`,
[`upstream`](#upstream-links), and the [federation](#federation) fields
`priority`, `root`, `import`, `export`, and `mounts`:

```toml
[cluster]
connect = [
  { url = "https://sibling.same-dc/", cost = 1 },
  { url = "https://us-east.example.com/", cost = 10, token = "PEER_JWT" },
]
```

Prices aren't static. A publisher can re-price a live announcement, which is
how a standby transcoder pool seeds a high cost and drops it once it's working.
A GOAWAY is not a price: a relay receiving one ranks every route learned from
that peer below every other available route, whatever the costs say, though
still above a route held unavailable. New
subscriptions go elsewhere when another route serves them, and an existing one
moves to another route of the same stream if there is one, or else finishes on
the draining peer. The drain never changes a price: the relay still
advertises the routes onward at their real cost. Over moq-lite 07 the claims
it makes for them also say they drain, so its peers rank them alike; older
wires carry only the price. A
relay whose session to a peer draining to restart has lived past
`backoff.healthy` redials it once, at once, which reaches a replacement serving
beside the draining process ([handoff](/bin/relay/config#handoff)). A session
drained before that, such as the redial when the draining process answered it
itself, stays until that process closes it, and the relay redials only then.

A route's price is the publisher's production cost plus the link costs it
crosses. A live publisher seeds 0, and caching never changes it.

## LAN discovery

On a LAN there may be no one to list. `[cluster.lan]` advertises this relay
over mDNS and dials the peers that advertise back, so a rack or a home lab
meshes with no seed list. A `moq --cluster-lan` process on the same network
joins the same mesh:

```toml
[cluster]
# Optional. Without it the relay advertises its listen port and fingerprint,
# the way `moq --cluster-lan` does.
node = "us-west.local:4443"

[cluster.lan]
enabled = true
# secret = "/etc/moq/cluster.key"     # Optional. A file holding 64 hex chars (openssl rand -hex 32).
# app = "default"                     # DNS-SD subtype; moq-cli shares this name.
# priority = 0                        # Ranks routes learned from LAN peers; see Priority.
```

A LAN peer authenticates with a credential carried in its mDNS record and is
never handed `cluster.token`. Without `secret`, anyone who can reach the
listener joins, so leave it unset only on networks you trust. With it, only
peers that hold the same key are discovered or accepted. The secret
authenticates the record; it does not hide the node URL. Peers advertising a
different `app` never discover each other.

## Dynamic peer lists

Point `api.url` at an HTTP(S) endpoint or local file returning a JSON
array of peers: bare URL strings and/or the same objects `connect` accepts.
The relay re-checks it (honoring `Cache-Control`, or
watching the file) and reconciles: new peers are dialed, missing ones dropped,
changed URLs redialed. A bad fetch keeps the last good list.

```json
["https://a.pop.example/?cost=1", {"url": "https://b.pop.example/", "cost": 2}]
```

```toml
[cluster]
node = "https://us-west.example.com/"

[cluster.api]
url = "https://api.example.com/cluster/peers"
```

HTTPS peer-list fetches present the same client certificate as cluster dials,
but authenticate the API with system roots and the hostname in its URL.
Mesh roots, fingerprints, insecure mode, and the mesh hostname override do not
apply to the API. For a private API, set `cluster.api.root` to PEM
paths (or repeat `--cluster-api-root`); these replace system trust
for API fetches only. Malformed roots fail startup, and files reload for new
connections when rotated.

Remote API URLs must use HTTPS; plaintext HTTP is accepted only for loopback
hosts. Redirects are refused: configure the final API URL, since its peer list
decides which relays receive the cluster token.

## Identity

Each relay has an identity that it uses for loop detection and routing, and
declares in SETUP on moq-lite-05 and later: a Hop ID added to each route's hop
list, or on `moq-lite-07` a Node ID naming the route's origin,
which it also adds to the hops of each route it forwards. It is random on every start, so a
restarted relay is a new node to the rest of the mesh, and there is no setting
to pin it: a moq-lite-07 Relay ID names one run of a relay.

A relay never dials its own `cluster.node`, so every relay can share one
`cluster.connect` list or API response. Peer URLs that differ only in query,
userinfo, fragment, or slashes name one peer and get one link. A relay
refuses a session that declares its own identity (its Hop ID, or on
`moq-lite-07` its Node ID), which means a peer URL reaches the relay itself
under another name, such as an IP for its hostname.

## Failure detection

A peer that crashes or drops off the network sends no goodbye, so a relay only
learns it is gone when the link goes quiet for [`quic.idle_timeout`](/bin/relay/config#quic)
(10s by default). Until then its routes stay in place and subscribes through
them go nowhere. Lower it to fail over faster; raise it if a lossy long-haul
link drops while the peer is still alive. The PING interval derives from it, so
leave `quic.ping_interval` unset.

Routes demote sooner than that. A peer link unheard for twice its PING interval
counts as stale, and the relay ranks the routes it learned there as
[draining](/bin/relay/config#limits-client-and-limits-peer), so subscribes prefer
another live path while the session waits out its idle timeout. Hearing the peer
again restores them. Set `[limits.peer.quic] ping_interval`, such as `"500ms"`, to
notice a quiet peer link sooner without probing every viewer that often.

QUIC uses the smaller of the two endpoints' idle timeouts
([RFC 9000 section 10.1](https://www.rfc-editor.org/rfc/rfc9000#section-10.1)),
so either relay on a link can shorten it for both. A set `quic.idle_timeout`
governs WebSocket links too; unset, they keep 30s, since their probes wait
behind TCP's retransmit backoff.

A route can stop delivering without going away: a peer that vanished without a
close keeps its session until the idle timeout, and one whose payload stalls
while the session stays up never times out. With `cluster.standby`, a relay
watches each track it reads from a peer on the next-best route to the same
identity, through a metadata subscription that carries frame headers alone. Once
a frame that route reported is still missing from the route the track reads after
the readers' max age (2 s for readers asking none), the track moves to the
standby's route, continuing from the first frame its readers lack, and stays
there while that route delivers.

```toml
[cluster]
standby = true
```

The same setting is `--cluster-standby` or `MOQ_CLUSTER_STANDBY`, and it is off
by default. Each read track then costs its standby's metadata subscription on a
second route. A group the serving route gives up as stale while it keeps
delivering newer groups on time is no reason to move, and a track quiet on both
routes never moves. A track moves alone: the rest of the broadcast stays on the
route it reads. A track whose subscription the serving route never answers moves
the same way. Only a route to a moq-lite-07 peer can be a standby: only that version
carries the broadcast's identity, which says two routes serve the same stream.

## Authentication

Peers dial with **mTLS** (recommended: `connect.tls.cert`/`key` on the dialer,
and on the listener a cluster port, `cluster.listen.bind` with its own `cert`,
`key`, and the cluster CA as `root`) or a **JWT** (inline `?jwt=` on a peer
URL, `token` on a peer object, or a shared `cluster.token` file for every
listed peer). A new token, from a rewritten `cluster.token` file or a peer's
changed token in the `api.url` list, renews the live session without dropping
its routes: in band on moq-lite-07, otherwise on a replacement session that
connects before the old one drains. Only a token replaces the token: a file
read empty, as one rewritten in place is between its truncate and its write,
keeps the current one, so stopping the shared token takes a restart. The accepting relay admits a peer like any client, so a mesh
needs an auth server that grants the cluster CA, such as
`moq auth serve --mtls-publish '' --mtls-subscribe '' --mtls-link peer`. An
accepted peer counts as a cluster peer only when its grant sets a `link`,
as `--mtls-link peer` does; otherwise what it announces counts as ingest here, like
a client's, and it lists [hidden](/concept/moq-lite#hidden-broadcasts) routes
only by asking, which a relay below moq-lite-07, or on moq-transport
without the hidden extension, cannot. Dials retry forever with jittered backoff
capped at 30s, so a rejected peer is loud in the logs rather than fatal. See
[Authentication](/bin/relay/auth#mtls).

The cluster port is QUIC only and refuses any client without a certificate at
the handshake, so the public `listen` can ask for none: some browsers abort a
connection whose server asks, even optionally. Peers name the port in the URL
they dial, such as `https://relay.example.com:4443`, and each relay's
`cluster.node` names its own cluster port too, so a shared peer list still
skips itself. `listen.tls.root` instead makes the certificate optional on the
public port.

The NixOS module (`services.moq-relay` in this repository's flake) wires the
same setup: `cluster.ca` and `auth.enable` on the relay peers dial into, and
`cluster.certFile` and `cluster.keyFile` on each relay that dials. Bring the CA
and certificates yourself, at paths outside the Nix store that the service user
can read. The cluster CA only issues client certificates; each relay still
serves a certificate its peers trust, so a leaf verifies the root it dials:

```nix
# root
services.moq-relay = {
  enable = true;
  auth.enable = true;
  tls.certs = [ { chain = "/etc/moq/root.pem"; key = "/run/secrets/moq-root.key"; } ];
  cluster.ca = [ "/etc/moq/cluster-ca.pem" ];
};

# leaf
services.moq-relay = {
  enable = true;
  auth.enable = true;
  tls.certs = [ { chain = "/etc/moq/leaf.pem"; key = "/run/secrets/moq-leaf.key"; } ];
  cluster = {
    connect = [ "https://root.example.com:4443" ];
    certFile = "/run/secrets/moq-cluster.pem";
    keyFile = "/run/secrets/moq-cluster.key";
  };
};
```

Cluster QUIC dials and redials use the Tokio listener on `cluster.listen.bind`
when set, otherwise `listen.bind`. Peers see the port they dial to reach this
relay. Choose a listener that can reach every peer. For example, an IPv4-only
listener cannot dial an IPv6-only peer. Leave `connect.bind` unset.

Without a Tokio QUIC listener, including on io\_uring workers without a
cluster listener, dials use `connect.bind`. Static and API peers share a client.
An ephemeral port may change after failed attempts. LAN dials take their own
ephemeral ports. Without static or API peers, the first `Cluster::connect`
registration reserves a fixed dial port until cluster close.

The `/nodes` [internal endpoint](/bin/relay/http#get-nodes) lists the peers
this relay dials, including peers still retrying, with their live transports and
how long ago each last connected.
