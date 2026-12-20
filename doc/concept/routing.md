---
title: Routing and Federation
description: How relays, CDN tiers, and local relays behind a firewall find each other's broadcasts and pick a path
---

# Routing and federation

One routing model serves a CDN's tiers, a local cluster that dials out to a
CDN, and an application holding several connections at once. Every node ranks
the ways it can reach a broadcast in the same order, so a mesh agrees on a
path without a coordinator. This page explains that model and walks through
a local relay federating with a CDN. [Clustering](/bin/relay/cluster) is the
`moq-relay` configuration reference, and the [moq-lite draft](/draft/moq-lite)
specifies the wire, in its Routing and Resolution sections.

Everything here describes moq-lite-07 (`moq-lite-07`). Older moq-lite versions
and moq-transport route by a hop list per broadcast instead, which
[Clustering](/bin/relay/cluster) covers alongside the translation between them.

## Four names

| Name | What it names | Lifetime |
| --- | --- | --- |
| **Node ID** | One run of a forwarding node, such as a relay process. | Random on every start; there is no setting to pin it. |
| **Identity** and **epoch** | One stream at a path: a continuous timeline of groups. A higher epoch continues the same identity. | Chosen by the publisher; see [Identity and recovery](/concept/identity). |
| **Claim** | A node's statement that it serves a path (or a prefix) under one identity, with the cost and priority it reaches it at. | Until withdrawn, or until no route reaches the node. |
| **Route** | A path through the mesh to a node, which every claim of that node shares. | Until a session on its path closes. |

Routes and claims have separate lifetimes. A relay keeps one best route to each
node, and when a session dies it names it to its neighbours, so every route
through it goes at once, without replaying the claims behind it. Each node
numbers its claim changes with a rising revision, and a neighbour keeps the copy
with the newest one, so a stale copy arriving late never revives a withdrawn
claim. Withdrawing one claim leaves the node's other claims, including other
claims of the same identity, in place. A claim of a prefix is a capability to
answer paths under it, not a list of live broadcasts.

A subscription moves only between claims of one identity, resuming from the
first frame its readers lack. A broadcast under another identity is another
stream: a restart, which readers request again. Neither a node's Node ID nor a
healthy alternative path permits splicing two identities together.

## Who routes

Only forwarding nodes exchange routes. Two endpoints exchange routes when both
declare a Node ID, which a session does only when its publish and subscribe
handles share one forwarding origin (`proxy` on, as `moq-relay` sets it), it is
linked as a peer or upstream rather than a client, and nothing confines it below
the whole tree. Every other session
exchanges claims alone:

- A publisher or viewer connected to a relay is not a node. Its relay announces
  the publisher's broadcasts as the relay's own claims, so a broadcast's claim
  belongs to the relay it entered, under the identity the publisher chose.
- An application whose origin leaves `proxy` off (the default for
  `origin::Config` in Rust and for the bindings' origin config) declares no
  Node ID, so no peer ever routes through it to reach anyone else. JavaScript
  (`@moq/net`) never declares one, so a browser tab never forwards.
- A peer admitted under a scoped [grant](/bin/relay/auth#the-contract), such as
  one rooted at a tenant's subtree, carries claims, never routes. The relay on
  each side re-announces what it takes across the grant under its own Node ID,
  and the claim keeps a **chain** naming every relay that carried it across a
  grant. A relay refuses a claim whose chain already names it, so a relay scoped
  behind a scoped relay never loops.

## How a path is chosen

A route's rank comes from the links it crosses: each link has a **priority**
(-128 to 127, default 0) and a **cost** (at least 1, default 1), both set by the
node that holds the link. A route ranks in this order:

1. **Not draining.** A route through a node that sent GOAWAY, or across a peer
   link that has gone quiet, ranks below every route that avoids it, whatever
   its priority or cost, and stays usable as a last resort while connected.
   Draining is a rank, never a price: the cost advertised onward is unchanged.
2. **Highest priority**, taken as the lowest priority of any link on the path.
   A strictly cheaper route on a lower-priority link still loses. Raising one
   link above those before it gains nothing, so demote the fallback instead.
3. **Lowest cost**, the sum of the link costs crossed. There is no hop-count term
   beyond each link's minimum cost of 1, and a cost of 0 is refused.
4. **Unmarked** ahead of [marked](#upstream-links) at an equal rank.

Among otherwise identical routes a node stays on the next hop it already uses,
so it never flaps between equals. A claim's rank joins its own cost and priority
with its route's, and the first node a request reaches picks the claim to serve
it by that rank. Equal claims of one prefix then split by the draft's Rendezvous
Hash of the requested path and the identity, so a pool of advertisers spreads
its paths and every relay picks the same one for a given path. The request
names the chosen claim's node, so later hops follow their own route to that
node instead of picking again. Repeat requests for a path share one upstream
subscription only when they name the same node, so merging them never changes
which claim serves them. [Choosing a
route](/concept/identity#choosing-a-route) lists the full resolution order,
including epochs, unavailable claims, and locally published broadcasts.

Link costs and priorities are configuration, per link on `moq-relay`
([Link costs](/bin/relay/cluster#link-costs), [Priority](/bin/relay/cluster#priority)).
A publisher prices its own claims and may re-price them live, as a standby pool
does. Across the whole path, including a scoped grant into another operator's
relays, costs add and the lowest priority wins, but each operator prices its
own links: there is no exchange rate between operators' costs and no
administrative cost domain. Nothing prices a link by measured round-trip time
or loss, and the mesh exchanges no full link-state topology; there is no TURN
relaying and no transit through a browser.

## Upstream links

Marking a link `upstream` keeps a node from carrying traffic between two of its
upstreams. A route learned on a marked link is never offered over another marked
link, while everything else still transits: what arrives on an upstream reaches
every unmarked link, and what arrives elsewhere reaches every upstream. An edge
relay marks its links to the core tier, and a local relay marks its links to
the CDN.

The mark travels with the route, so a node further away still knows a route
crossed a marked link. It breaks ties only: a strictly cheaper marked route still
wins over an unmarked one at the same priority, which is why the one-copy recipe
below uses priority, not the mark, to keep a backup uplink idle.

## Applications choose connections

An application decides which sessions it opens, whether to a CDN, a local relay,
or another peer, and ranks each by the priority of the origin handle it gives
the session: `origin::Producer::with_priority` in Rust and `Producer.withPriority`
in JavaScript. Feed every session into one origin and it resolves each path
across all of them by the rank above.

A client that reaches a CDN both directly and through a local relay keeps the
CDN session as a fallback by giving its handle a priority below every link on
the local relay's path to the CDN. Its reads of a CDN broadcast then move onto
the local relay without a restart once that session is up, since both reach the
same identity, and the CDN serves each track once, to the local relay, holding
no unused subscription for the client.

Leave `proxy` off unless the application should carry other nodes' traffic. It
is an origin-wide setting, so an application that forwards between some
sessions but not others gives the non-forwarding sessions an origin of their
own.

## Walkthrough: a local cluster behind a firewall

Two local relays, `local-a` and `local-b`, sit behind a firewall that admits no
inbound connections. Cameras publish to them, and viewers on the local network
watch both local and CDN broadcasts. The CDN serves tenant `tenant-a`.

### Scoped admission

Each local relay dials the CDN; the CDN never dials in. The CDN's auth admits
each dial with a grant that links it as a peer and roots it at the tenant:

```json
{ "publish": ["**"], "subscribe": ["**"], "root": "tenant-a", "link": "peer" }
```

The local relay marks the link `upstream` and roots it at the same path, so
`tenant-a/cam` on the CDN is `tenant-a/cam` locally too:

```toml
# local-a.toml
[cluster]
connect = [
  { url = "https://cdn-1.example.com/", token = "TENANT_A", upstream = true, root = "tenant-a" },
]
```

The grant scopes the link, so it carries claims. Broadcasts outside
`tenant-a` stay where they are. `import` and `export` on the peer entry narrow
what the link carries from the local side ([Peer
scope](/bin/relay/cluster#peer-scope)).

### Two-way delivery

One outbound session carries both directions. A camera publishing
`tenant-a/cam` on `local-a` becomes a claim of `local-a`, which the CDN relay
re-announces as its own, so a CDN viewer reads it over the session `local-a`
opened. A CDN broadcast reaches `local-a` the same way. Neither side sees
paths outside the grant.

### Two uplinks, one copy

Now `local-b` joins with its own uplink, as a backup, and peers with `local-a`
over an ordinary link:

```toml
# local-b.toml
[cluster]
connect = [
  { url = "https://cdn-2.example.com/", token = "TENANT_A", upstream = true, root = "tenant-a", priority = -1 },
  "https://local-a.lan/",
]
```

`local-a` must admit `local-b`'s dial as a peer over the whole tree, such as
with `moq auth serve --mtls-publish '' --mtls-subscribe '' --mtls-link peer` for
relays holding cluster certificates
([Authentication](/bin/relay/cluster#authentication)). A dial admitted without
a `link` counts as a client: it carries claims alone, as a publisher's session
does, and the two relays exchange no routes.

`local-b` reaches a CDN broadcast through `local-a` at priority 0 rather than
over its own uplink at -1, even when its uplink is cheaper, so both local
relays share the one copy crossing `local-a`'s uplink. At equal priority each
relay takes whichever path costs less from where it sits, so where its own
uplink is the cheaper path to a broadcast it pulls a copy of its own.

The `upstream` mark keeps the CDN's own traffic off the local network: what
`local-a` learns from `cdn-1` never goes out to `cdn-2` through `local-b`, so
the two CDN relays never reach each other through the firewall. CDN content
still flows in and local content still flows out, including through a peer
whose own uplink died.

A local relay with uplinks to two peered CDN relays offers each broadcast as
two claims of one identity there, so a CDN reader moves from one to the other
without a restart when one uplink is lost.

### Partition and healing

When `local-a`'s uplink dies, `local-b` fails over to its own and `local-a`
reaches the CDN through `local-b`. Readers move without a restart, since the
broadcast keeps its identity on every path.

When the link between the two local relays fails instead, each still reaches
the other's cameras through the CDN, at the cost of both uplinks, and a
subscription moves there without a restart. Once the local link returns, its
cheaper route wins again.

When no route reaches a claim at all, the relay shows it to its readers as
unavailable rather than ended, for 800 ms (the time a reroute across the
longest path of 32 hops takes to settle at 25 ms each), and then withdraws it.
Losing a route never manufactures the end of a track, and nothing about a lost
claim outlives that debounce.

A local relay that restarts comes back as a new Node ID, and its claims return
from the new node. A broadcast that returns under a new identity, such as one
published in the relay's own process, is a restart, which CDN readers request
again; readers of other broadcasts carry on.

### Versions

The mark and the priority cross a relay only on moq-lite-07. A moq-lite-06 or
moq-transport link between local relays drops both, so CDN traffic may transit
the local network and the backup's lower priority is lost. Run moq-lite-07 on
every link between local relays that share uplinks; [Priority](/bin/relay/cluster#priority)
covers how older links rank during a rolling upgrade. Relays of the newest and
previous release interoperate during such an upgrade, and an existing mesh
never has to move to an edge/core layout.

## Failure detection

A clean close or GOAWAY takes effect immediately. After two PING intervals
without hearing from a peer, the relay ranks its routes as draining until it
hears from the peer again. The QUIC idle timeout (10 s by default) closes the
session. Shortening it can disconnect slow peers and cannot detect stalled
video while audio or control traffic keeps the session alive.

For that case, enable [`cluster.standby`](/bin/relay/cluster#failure-detection)
on the relay that can choose another path. On moq-lite-07 it watches frame
headers on one alternate route to the same publisher-supplied identity per
track with payload demand. Readers share that extra subscription. If a
reported frame is still missing after the readers' max age (2 s when unset),
only that track moves. It resumes at the first missing frame and stays on
the working route even after the cheaper one recovers.

When both routes go quiet, the relay keeps reading the same route and tries
other standbys with increasing waits. If several publishers share a path,
the same option also lets an advancing publisher replace a silent one for
unpinned readers after the relay checks the silent publisher's other routes.

## Checking a deployment

Measure announcement churn, idle work, active continuity, and retained state
separately: fewer control bytes does not prove cheaper runtime work. An
application that hands its reads from one connection to another checks that
handoff itself: the sessions it keeps stay connected, and demand it no longer
uses is released. `moq-relay`'s federation tests prove it for a client holding
both a CDN session and a local-relay session.
