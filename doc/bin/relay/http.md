---
title: HTTP
description: The relay's HTTP endpoints for debugging, history, health, and metrics
---

# HTTP Endpoints

`[web.http]` and `[web.https]` serve public endpoints; `[internal]` serves
operational ones that must stay private.

## Public

| Endpoint | Returns |
| --- | --- |
| `GET /announced/<prefix>` | Broadcasts announced under the prefix, named relative to it. |
| `GET /fetch/<broadcast>/<track>?group=N` | The group starting at `N` in the track’s timescale, or the latest by default. The relay waits for initial announcements from its direct peers before choosing a route. It returns `404` if the broadcast is then unannounced or the group is missing. A track reaching the relay over moq-lite 05 or 06 serves only the latest. A group past the live edge of a track fed over `moq-lite-07` is waited for until it is produced, or `504` after 30 seconds. |
| `GET /certificate.sha256` | The fingerprint of the first configured TLS certificate, for pinning a self-signed dev certificate. |
| `GET /health` | `200 ok`, unauthenticated, for load balancers. |

```bash
curl http://localhost:4443/announced/demo
curl http://localhost:4443/fetch/demo/bbb.hang/catalog.json
```

`moq announced` and `moq fetch` answer the same questions over MoQ; see
[Inspect a relay](/bin/inspect).

[Aggregate mode](/bin/relay/config#stats) counts `/fetch` and `/announced` as
requests in node totals. Full mode also attributes requests to the token's tier
and root and fetched payload to its broadcast path. Neither opens a session. Both endpoints return private,
non-cacheable responses. `/fetch` serves binary data, so save it to a file or
parse it as the track's format.

GET routes on the public router, including ones an embedder merges in, get a
wildcard CORS origin unless the route sets its own. Tokens sent over plain HTTP
are visible on the wire, so use HTTPS in production.

## Internal

```toml
[internal]
listen = "127.0.0.1:9101"
```

The listener is unauthenticated and must stay on loopback or a trusted private
network. Requests carrying an `Origin` header are refused. Ops tools must use
the listener's literal IP and port, or `localhost` on loopback; other hostnames
are refused to prevent DNS rebinding. A proxy must preserve that authority
rather than forward the caller's `Host`.

### GET /metrics

Prometheus scrapes OpenMetrics text with payload bytes, frames,
groups, announces, subscriptions, and viewers split by `tier` and `role`;
requests and sessions by `tier`; and accept-loop counters per TCP listener. Payload counters accumulate for the
node's lifetime and leave out the stats feed's own traffic. Every counter fed by
sessions and requests, through the wire and control bytes below, counts only
when [stats](/bin/relay/config#stats) are collected, by default whenever the
internal listener is set. Aggregate mode combines
all tiers under `tier=""`. Full mode keeps tiers separate. Host CPU and memory
belong to a node exporter.

`moq_relay_tokio_tx_oversized_total{worker}` counts data datagrams rejected as
too large on the public Tokio QUIC listener. Each segment of a batched send
counts separately. MTU probes and sends from a separate cluster listener are
excluded. The shared runtime reports `worker="0"`.

`moq_relay_inflated_bytes_total` counts the bytes the relay inflated from
[compressed tracks](/concept/compression) for readers that cannot carry
compression, once per group however many share the copy.

`moq_relay_retrieval_events_total{event}` counts past-group retrieval by a fixed
set of events, node-wide and without a `tier`: cache hits and rejections, fills
queued, joined or unavailable, native range, probe and shared-subscription
control messages flushed upstream, and readers returned or failed. A flush means
the local writer completed, not that the peer received it or that payload
arrived. Collected in aggregate and full modes.

`moq_relay_wire_tx_bytes_total` and `moq_relay_wire_rx_bytes_total` sum the
per-session [transport counters](/concept/stats#presence) by `tier`, including
internal sessions and the stats feed. Compare them with payload to spot
transport overhead and idle traffic. Transports that do not report them
contribute zero.

`moq_relay_wire_lost_bytes_total`, `moq_relay_cwnd_blocked_microseconds_total`,
and `moq_relay_pacing_blocked_microseconds_total` sum the per-session
[congestion counters](/concept/stats#presence) by `tier`: the sent bytes
declared lost, which over `moq_relay_wire_tx_bytes_total` is the loss rate, and how long data
ready to send waited on a full congestion window or on the pacer. Wait time
growing while credit stays flat points at the network rather than connection
credit; a tier sums many sessions, and stream-level credit is not counted, so
it cannot rule a peer out.

`moq_relay_credit_stalls_total` and `moq_relay_credit_stalled_microseconds_total`
sum the per-session [credit stalls](/concept/stats#presence) by `tier`: how often
and how long a connection's writes waited on the peer's connection-level
flow-control credit (`MAX_DATA`). Time growing here, while loss stays flat, means
peers stopped granting credit rather than the network slowing delivery.
The receiving side says why: `moq_relay_credit_held_readers_microseconds_total`
and `moq_relay_credit_held_evicted_microseconds_total` sum, by `tier`, how long
peers had a connection's whole receive window spent while this relay evicted
nothing, waiting on a reader that had not looked at its data yet (a reader
behind) or on an evicted reader yet to stop its stream.

`moq_relay_control_tx_bytes_total` and `moq_relay_control_rx_bytes_total`
count control-message bytes by `tier` and `class` (`session`, `announce`, `track_info`, `subscribe`, `fetch`,
`probe`, `auth`, `goaway`, `other`) to spot control-heavy sessions. They
include message size prefixes but leave out media payload and transport
overhead such as QUIC framing, ACKs, and retransmissions.
`moq_relay_control_tx_messages_total` and `moq_relay_control_rx_messages_total`
count the same messages by number, so an announce storm shows as a rate
rather than as bytes.

`moq_relay_sessions_connected` is a gauge of connected sessions by `tier` and
`state`: `active` if media payload moved through the session, either way,
within the last 10 seconds, `idle` otherwise. Transport and control bytes alone
leave a session idle. Moves are noticed when the stats are read, by a scrape or
the stats feed, so with no other reader the window is effectively the scrape
interval. Regress process CPU and memory against both to price an idle session
apart from one forwarding media.

`moq_relay_cache_used_bytes` is everything the [group cache](/bin/relay/config#cache)
charges: cached payload plus its bookkeeping. `moq_relay_cache_pinned_bytes` is
the part pressure never evicts while its tracks live: each live track's newest
group, the floors behind the tracks it originates, and consumer pins. `moq_relay_cache_capacity_bytes` is the current capacity, as the
headroom governor last set it when one runs, and is absent when the cache is
unbounded. The cache converges on the larger of the capacity and the pinned
bytes. None of these is process memory: RSS also holds the allocator's slack and
everything else the relay allocates.

A few worth alerting on:

- `moq_relay_accept_failures_total{class="exhausted"}`: the process ran out of
  a resource `accept` needs.
- `moq_relay_sessions_refused_total`, by `reason`. A rise in `unavailable`
  points at the auth server; a rise in `refused` at the credentials clients
  present. Each attempt counts, so a client that retries is counted again.
- `moq_relay_sessions_failed_total`, by `tier` and `kind` (`idle_timeout`,
  `transport`, `application`, `expired`): admitted sessions that ended
  abnormally. A clean close is not a failure. Reported only while
  [stats](/bin/relay/config#stats) are enabled.
- The moq-lite-07 [route layer](/concept/stats#presence), by `tier`, while
  [stats](/bin/relay/config#stats) are enabled:
  `moq_relay_route_changes_total` and `moq_relay_route_rewrites_total` (route
  changes a peer caused, and the broadcasts each rewrote),
  `moq_relay_route_withdrawals_total` by `direction` (`sent`, `received`) and
  `kind` (`dead`, `drain`), `moq_relay_route_refusals_total` by `reason`
  (`path`, `scope`, `looped`), and `moq_relay_route_sessions_closed_total` by
  `kind` (`stalled`, `malformed`, `role`, `unasked`, `other`, and `overrun`,
  which is no longer counted and stays 0). Compare a canary relay's rates with its neighbours' while rolling
  out a release.
- `moq_relay_stale_bytes_total` and friends: content dropped for drifting past
  a subscriber's latency budget.
- `moq_relay_draining_sessions`: sessions and dialed cluster links sent a GOAWAY
  during a [shutdown drain](/bin/relay/config#shutdown) that have not left yet.
- `moq_relay_panics_total`: bugs that closed one session instead of the
  relay. Each logs an error with the message and the session's span. A panic
  in a long-lived task (the origin, the cache governor, the certificate reload,
  the stats publisher) exits the relay instead.

With `--runtime-io-uring`, each QUIC worker also reports `moq_relay_uring_*`
counters under a `worker` label. Datagrams per enter and the SQE/CQE
histograms show whether syscalls carry useful work. Compare turns and
queue-pressure enters with throughput: flushing deferred work can remove
empty busy turns, so enters/turn alone does not grade efficiency.
`moq_relay_uring_passes_total` over turns is how many passes over its woken
tasks a turn runs; a ratio near the default budget of 4 shows heavy use of
the pass budget but does not prove that work spilled into the next turn. The
histograms include empty enters. A dead worker shows stuck zeros rather than
disappearing. The `*_pool_bytes` gauges are the UDP buffer space each worker
has allocated; pools grow under load and keep their high-water size. Most of
it is reserved rather than resident: RSS grows by the buffer pages datagrams
have touched.

### GET /sessions

Live sessions on this node. Query parameters filter on the fields the auth
server already saw (`id`, `prefix` covering the dialed path, `remote` as an IP or CIDR,
`transport`, `tls.name`, `identity`, ...); every given field must match, and an empty
filter is everyone. Each entry is a subset of the auth request's fields plus
start time, never `query` or `token`. A session stays listed until its end report finishes;
`closed`, when present, is the Unix seconds timestamp of its observed closure,
so tooling can separate open sessions from those finishing their report.

```bash
curl 'http://127.0.0.1:9101/sessions?prefix=demo'
```

### POST /sessions/revalidate

The same filter, re-checked now: the relay asks the auth server again for each
match and applies its answer. See [push](/bin/relay/auth#push). One node, no
cluster fan-out.

```bash
curl -X POST 'http://127.0.0.1:9101/sessions/revalidate?id=00ff'
```

### GET /nodes

Every outbound peer this relay is configured to dial, including those still
connecting or retrying, so an entry with no `connections` is a peer that is down.
`node` is the peer's identity without credentials: its URL, or the mDNS instance
of a LAN peer that advertised no node URL.
Each live connection carries the `conn` ID its log lines use and its transport
(`quic`, `webtransport`, `websocket`, ...).
`last_connected_seconds_ago` is the time since a session to the peer last
connected, kept across disconnects, failed attempts, and a redial for a new
cost or token. It is null until the first successful connect, and the peer and
its history go away once it is removed from the peer list.
`reconnects` counts the peer's returns to service after that first connect,
whether its session redialed, a failed attempt was retried, or a replaced dial
took over once the old one had ended. A replacement that connected before the old
session left is not one, even when seen after it. Returns between two reads of the connection count
too, except while a credential renewal overlaps two sessions, when either may
have been serving. `last_disconnected_seconds_ago` is the time since
the peer's last session ended with none left, null until it first does.
Peers that dialed this relay are not listed, since they declare no URL.

```json
{ "nodes": [{ "node": "https://us-east.example.com/", "connections": [{ "id": 3, "transport": "webtransport" }], "last_connected_seconds_ago": 12.5, "reconnects": 1, "last_disconnected_seconds_ago": 14.0 }] }
```
