---
title: HTTP
description: Public and internal HTTP endpoints exposed by moq-relay
---

# HTTP Endpoints

`[web.http]` and `[web.https]` serve public endpoints; `[internal]` serves unauthenticated operational endpoints and must stay on loopback or a private network.

## Public

| Endpoint | Returns |
| --- | --- |
| `GET /announced/<prefix>` | Snapshot of currently announced broadcasts under `<prefix>`, one path per line. |
| `GET /fetch/<broadcast>/<track>?group=N` | Raw payload bytes of group `N` (or the latest group if omitted). Returns `404` if missing, `504` after 30s if waiting past the live edge, or `502` if the upstream source fails. |
| `GET /certificate.sha256` | SHA-256 fingerprint of the TLS certificate (for local self-signed dev certs). |
| `GET /health` | `200 ok` while the process runs, even while draining. Unauthenticated, for liveness probes. |
| `GET /ready` | `200 ok` while serving, `503` once a [shutdown drain](/bin/relay/config#shutdown) starts. Unauthenticated, for load balancers. |

```bash
curl http://localhost:4443/announced/demo
curl http://localhost:4443/fetch/demo/bbb.hang/catalog.json
```

`/announced` and `/fetch` use the same path-based authentication as MoQ sessions; use HTTPS in production when passing `?jwt=`. A request your auth server refuses with reason `limit` gets `429 Too Many Requests`: retry it later. See [Inspect a relay](/bin/inspect) for the live MoQ CLI equivalents (`moq announced`, `moq fetch`).

One client address (an IPv4 address or an IPv6 /64 prefix) may read 32 `/announced` listings at once, and one IPv6 /48 may read 64; each gets `429 Too Many Requests` past that; the relay sends 256 at once in all and answers `503 Service Unavailable` past that. Retry either later.

The public web ports and the `tcp://` and `tls://` listener also close new connections past 32 from one address, 128 from one IPv6 /48, or 1,024 in all, that have not finished their handshake or sent a first HTTP request. Established sessions and idle keep-alive connections don't count. Clients behind a TCP proxy that hides their addresses share one address's limit.

WebSocket clients cannot connect at the paths `/health` and `/ready`.

## Internal

```toml
[internal]
listen = "127.0.0.1:9101"
```

Keep `[internal]` private: it requires no auth, rejects requests with an `Origin` header, and only accepts literal IP or `localhost` `Host` headers to prevent DNS rebinding.

### GET /health, GET /ready

The same probes as on the public listener, for checks that stay off the public port.

### GET /metrics

Prometheus OpenMetrics text. Setting `internal.listen` defaults [`stats.mode`](/bin/relay/config#stats) to `aggregate`, combining all traffic under `tier=""`, including reads of `.stats`. Set `stats.mode = "off"` to opt out. Embedders can supply a full registry for per-tier counters. Scrapes read a snapshot and never prune the registry.

Key metrics to watch and alert on:

- **Traffic & sessions**: payload bytes/frames/groups, `moq_relay_sessions_connected{tier,state="active"|"idle"}`, `moq_relay_wire_tx_bytes_total` / `rx`, `moq_relay_wire_lost_bytes_total`, and `moq_relay_stale_bytes_total` (dropped past latency budget).
- **Timeliness & loss**: how late media runs and what never arrived; see [below](#timeliness-and-loss).
- **Cache**: `moq_relay_cache_used_bytes`, `moq_relay_cache_pinned_bytes`, and `moq_relay_cache_capacity_bytes`.
- **Health & errors**: `moq_relay_accept_failures_total`, `moq_relay_sessions_refused_total{reason}` (`reason="limit"` counts clients past a session limit), `moq_relay_sessions_failed_total{kind}` ([kinds](/concept/stats#presence)), `moq_relay_draining_sessions`, and `moq_relay_panics_total`. An [embedder](/lib/rs/) that drains clients before cluster links also gets `moq_relay_drain_forced_total{tier}`, the sessions the client drain's deadline cut; any other relay exits at that deadline and logs the count instead.
- **TLS certificates**: `moq_relay_tls_certificate_not_after_seconds{listener,index,name}` is each served certificate's expiry in Unix seconds, and `moq_relay_tls_reload_failures_total{listener}` counts reloads that failed and kept the old certificate. `listener` is `quic`, `https`, or `cluster` (`tcp` when TLS over TCP runs without QUIC), and `index` is the certificate's place in the config. An expired certificate is still served, with a warning in the log. Alert before expiry with `moq_relay_tls_certificate_not_after_seconds - time() < 7 * 86400`. The counter follows file changes, not rotations: writing files in place, or the certificate and key one at a time, can count failures before the reload succeeds. Certificates an embedder's custom resolver serves are not listed.
- **Flow control & routing**: `moq_relay_credit_stalls_total`, `moq_relay_cwnd_blocked_microseconds_total`, and `moq_relay_route_*` counters for cluster health.
- **Build**: `moq_relay_build_info{version}` is always `1`; join on it to compare versions during a rollout.

#### Timeliness and loss

| Series | Counts |
| --- | --- |
| `moq_relay_egress_lag_bytes{tier}` | Histogram of live bytes produced for each viewer, by how many seconds its last acknowledged frame trails the live edge. Only transports that report acknowledgments. |
| `moq_relay_ingress_drift_bytes{tier}` | Histogram of live bytes received, by how many seconds late each frame arrived against its track's best pace over the last 60 s. |
| `moq_relay_dropped_bytes_total{tier,role}` | Payload written to a viewer but still unacknowledged when its group stream ended. |
| `moq_relay_dropped_frames_total{tier,role}` | Frames with any such payload. |
| `moq_relay_dropped_groups_total{tier,role}` | Groups with any such payload. |
| `moq_relay_ingress_timestamp_regressions_total{tier}` | Live frames received with a timestamp below the previous group's newest: the publisher's timeline went backwards. |

`dropped` is media the relay sent and the viewer never confirmed; `moq_relay_stale_*` is media it skipped without sending. Only `role="publisher"` (egress) counts drops, and datagrams never do.

Both histograms weigh by bytes, not frames: `_count` is bytes, and `le` is in seconds (`0.05`, `0.1`, `0.25`, `0.5`, `1.0`, `2.0`, `5.0`, `+Inf`). `_sum` is in byte-seconds and counts every byte at its bucket's lower bound (`0` for the first bucket, `5` for the last), so `_sum / _count` is a floor on the average delay, not the average: a relay whose bytes all lag under 50 ms reports `0`. Alert on a share of bytes instead, such as the share lagging a second or more:

```promql
1 - sum(rate(moq_relay_egress_lag_bytes_bucket{le="1.0"}[5m])) / sum(rate(moq_relay_egress_lag_bytes_count[5m]))
```

### GET /sessions

Each session's `node` is `cluster.node` or `""` when unset, matching the auth request.

Lists live sessions on this node. Filter with query parameters matching auth request fields (`id`, `prefix`, `remote` IP/CIDR, `transport`, `node`, `local`, `server_name`, `alpn`, `role`, `tls.name`, `tls.fingerprint`, `tls.issuer`, `identity`):

```bash
curl 'http://127.0.0.1:9101/sessions?prefix=demo'
```

For QUIC and WebTransport, `remote` shows the peer’s current IP and port after migration. The `remote` IP/CIDR filter on both `GET /sessions` and `POST /sessions/revalidate` follows that address. Admission and per-IP session limits keep using the address seen at accept time.

Each established session carries its transport's counters under `stats`, which `/metrics` never breaks out per session (other fields trimmed here):

```json
{ "sessions": [{ "id": "00ff", "path": "/demo", "stats": { "sampled_seconds_ago": 0.08, "rtt_seconds": 0.025, "estimated_send_rate": 8000000, "bytes_sent": 48210, "bytes_received": 1932, "bytes_lost": 0, "packets_sent": 61, "packets_received": 40, "packets_lost": 0, "streams_evicted": 0, "credit_stalls": 0, "credit_stalled_seconds": 0.0, "datagrams_unrouted": 0 } }] }
```

- Counters are totals since the session connected, and `estimated_send_rate` is bits per second.
- A missing field is one the transport does not report, not a zero. `stats` is missing until the session is established and once it closed.
- A listing returns the latest sample and requests a new one, so the first read of a session can be old. Check `sampled_seconds_ago`, or list again after 100 ms.

### POST /sessions/revalidate

Forces immediate auth re-checking for every session matching the same query filters (see [Push](/bin/relay/auth#push)):

```bash
curl -X POST 'http://127.0.0.1:9101/sessions/revalidate?id=00ff'
```

The reply names each matching session in `ids` (`202 Accepted` when sessions match, `200 OK` with an empty list when none match), including one still being admitted, which `/sessions` does not list yet and which re-checks once admitted.

### GET /nodes

Lists configured outbound cluster peers, their active transport and connection ID, `observed_address`, `reconnects`, and time since last connect/disconnect:

```json
{ "nodes": [{ "node": "https://us-east.example.com/", "connections": [{ "id": 3, "transport": "webtransport" }], "observed_address": null, "last_connected_seconds_ago": 12.5, "reconnects": 1, "last_disconnected_seconds_ago": 14.0 }] }
```
