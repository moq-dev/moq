---
title: Configuration
description: TOML configuration reference for moq-relay
---

# Configuration

Run `moq-relay relay.toml`. Every key is also a CLI flag and `MOQ_*` environment variable (`listen.tls.cert` -> `--listen-tls-cert` / `MOQ_LISTEN_TLS_CERT`; exceptions: `listen.bind` is `--listen` / `MOQ_LISTEN`, and `cluster.listen.bind` is `--cluster-listen` / `MOQ_CLUSTER_LISTEN`). Precedence is CLI, then env, then file, then defaults. Unknown `MOQ_*` variables fail startup. A bare boolean flag such as `--runtime-pin` turns it on, and `=false` turns one off, as in `--web-ws=false`. Run `moq-relay --help` for the complete flag list.

## \[listen]

The public QUIC listener defaults to `listen.bind = "[::]:443"`. To serve only TCP or Unix sockets, set their binds and omit `listen.bind`.

For a relay that only dials peers or accepts them on `cluster.listen`, set `listen.enabled = false` (`--listen-enabled=false` or `MOQ_LISTEN_ENABLED=false`). This disables public QUIC, TCP and Unix sockets. Omit public binds, TLS and routing settings. Leave `runtime.workers` on `"auto"` or `"shared"`. LAN discovery needs a public QUIC port.

Cluster and web listeners remain independent. Supply their own certificates for cluster mTLS or HTTPS. A cluster listener still uses the optional `listen.reset.secret`.

When the public listener is disabled, omit `listen.version` unless a cluster listener or a web listener with WebSockets enabled uses it. Omit `listen.timeout` unless a cluster, web or internal HTTP listener uses it. The relay rejects unused settings at startup. Only listeners configured on the relay count, even if an application later serves `relay.web().routes()` on its own socket.

```toml
[listen]
enabled = true
bind = "[::]:443"                    # QUIC (UDP). Omit for a stream-only relay.
# version = ["moq-lite-07"]          # Restrict accepted protocol versions.
timeout = "30s"                      # Handshake + auth deadline, also closing HTTP connections that make no progress ("none" waits forever).
# preferred_v4 = "198.51.100.1:443"  # Optional unicast IPv4 QUIC preferred_address for anycast relays.
# preferred_v6 = "[2001:db8::1]:443" # Optional unicast IPv6 QUIC preferred_address.

[listen.tls]
cert = "cert.pem"                    # Certificate chain and private key (auto-reloaded on change).
key = "key.pem"
# generate = ["localhost"]           # Or self-signed cert for local dev.
# root = ["peer-ca.pem"]             # Optional client CA(s) for mTLS.

[listen.reset]
secret = "/etc/moq/reset.key"        # 64 hex chars (`openssl rand -hex 32`) for stateless QUIC resets on restart.

[listen.lb]                          # Optional QUIC-LB server ID in connection IDs.
id = "01"
nonce = 8

[listen.lb.forward]                  # Forward misrouted anycast/VIP packets to their owning relay.
bind = "10.0.0.1:4443"
key = "/etc/moq/forward.key"
peers = "/etc/moq/peers.toml"        # Map of `"01" = "10.0.0.1:4443"`; reloaded on change.

[listen.tcp]                         # Optional qmux over TCP (TLS follows [listen.tls] unless `tls = false`).
bind = "127.0.0.1:4444"
tls = false                          # Keep local-worker TCP plaintext when [listen.tls] is configured.

[listen.unix]                        # Optional qmux over a Unix socket, gated by OS peer credentials.
bind = "/run/moq/internal.sock"
allow.uid = [1001]
```

## \[quic]

Transport tuning applied to accepted and dialed connections:

```toml
[quic]
congestion_control = "kbr"           # "kbr" (default, BBR v3 tuned for live media), "bbr", "cubic", or "unlimited" (tests).
max_streams = 10000                  # Concurrent streams each side may open, per direction.
# max_local_streams = 10000          # Concurrent streams the relay may open, per direction (unset follows max_streams).
# idle_timeout = "10s"               # Drop silent connections (default: 10s QUIC, 30s QMux/WebSocket; "none" disables).
# ping_interval = "3s"               # Keep-alive interval (unset derives 3/10 of idle_timeout).
gso = true                           # UDP segmentation offload.
mtu_discovery = true                 # Path MTU discovery.
receive_window = 4194304             # Per-connection receive window (4 MiB; ~270 Mbps at 100 ms RTT).
stream_receive_window = 4194304      # Per-stream receive window (4 MiB).
send_window = 4194304                # Outgoing data held until acknowledged (4 MiB).
# qlog = "/var/log/moq/qlog"         # Write qlog traces to an existing directory.
# keylog = "/private/keys.log"       # TLS keylog for packet captures (mode 0600; debugging only).
```

`max_streams` limits both ends of a connection: the streams a client may open and the streams the relay opens to it. MoQ opens a stream per group, so a value low enough to restrict clients can also hold back the groups the relay sends them. Set `max_local_streams` to give the relay's own streams a separate limit; the client's own stream limit still applies.

<a id="session-and-peer"></a>

## \[limits.client] and \[limits.peer]

Per-session resource bounds. `[limits.peer]` applies to grants marked `peer` or `upstream` and to dialed cluster links.

```toml
[limits.client]
announces = 1000                     # Simultaneous broadcast announcements.
tracks = 1000                        # Simultaneous listed tracks.
ranges = 1000                        # Ranges its subscriptions list beyond the first of each.
announce_bytes = "256KiB"            # Total announced path bytes.
live_edges = "256MiB"                # Live-edge cache bytes per client session ("none" = unbounded).

[limits.peer]
announces = 100000
tracks = 100000
announce_bytes = "16MiB"
live_edges = "none"

[limits.peer.quic]
max_streams = 100000                 # Higher limits for multiplexed relay-to-relay links.
# max_local_streams = 100000         # Streams the relay may open on them (unset follows this max_streams, not [quic]).
receive_window = 67108864            # 64 MiB (~5 Gbps at 100 ms RTT).
send_window = 67108864
# ping_interval = "500ms"            # Notice quiet peer links sooner without probing every viewer.
```

Exceeding `announces` or `announce_bytes` closes the session with `TOO_MANY_REQUESTS`. An announcement above several prefixes the session may publish counts once for each, and so does one the relay sends above several prefixes the session asked for. Exceeding `tracks` fails that track listing alone without closing the session. A subscription that takes the session past `ranges` is refused with `NOT_SUPPORTED`, and the session stays open. Peers have no `ranges` limit.

## \[runtime]

On Linux, QUIC connections run on single-threaded `SO_REUSEPORT` workers by default, one per core, so each connection stays on one thread. Set `workers = "shared"` to opt out on a host that refuses reuseport steering or when another same-user relay needs the same port on a different address. Off Linux, or for a relay with no QUIC listener or with a `[listen.lb] id` (QUIC-LB), the default is `"shared"`. Explicit `"auto"` still requires Linux reuseport workers when it would start them and is refused off Linux.

```toml
[runtime]
workers = "auto"                     # "auto" (one per core, the default on Linux), an integer count, or "shared".
pin = false                          # Pin each worker to a CPU core (enable only on dedicated relay hosts).
io_uring = false                     # Experimental Linux 6.12+ io_uring workers.
```

## \[web]

```toml
[web]
ws = true                            # Serve WebSocket fallback on [web.http] / [web.https].

[web.http]
listen = "[::]:4443"                 # HTTP: /certificate.sha256, /announced, /fetch, /health, /ready, ws:// fallback.

[web.https]
listen = "[::]:443"                  # HTTPS, wss:// fallback, and tls:// cluster links.
# Uses the [listen.tls] certificate, on disk or generated, unless you set both here:
# cert = "cert.pem"
# key = "key.pem"
# root = ["https-client-ca.pem"]     # Optional client CAs for HTTPS mTLS.

[internal]
listen = "127.0.0.1:9101"            # Unauthenticated /health, /ready, /metrics, /nodes, /sessions, /sessions/revalidate. Keep private.
```

See [HTTP endpoints](/bin/relay/http).

## \[auth]

Set exactly one of `url` or `public*`:

```toml
[auth]
url = "http://127.0.0.1:4440/"       # Auth server (`moq auth serve` or custom). https:// and unix:// supported.
# root = ["auth-ca.pem"]             # Private CA for an https:// auth server; the client cert comes from connect.tls.
# public = "anon"                    # Or static anonymous prefix ("" = everything, dev only).
# public_subscribe = ["anon", "demo"]
# public_publish = ["anon"]
```

See [Authentication](/bin/relay/auth).

## \[cluster]

```toml
[cluster]
connect = ["https://us-east.example.com/?cost=10"]   # Peer URLs or {url, cost, priority, token, upstream, fingerprints, root, import, export, mounts, dial, accept, push, listen}.
node = "https://us-west.example.com/"                # This relay's own URL (skipped when present in shared peer lists).
token = "cluster.jwt"                                # Shared JWT file for peers without an inline token.
# tier = "edge"                                      # Stats tier for dialed links and LAN peers.
# max_hops = 32                                      # Legacy hop cap on moq-lite-03..06 (1..=32); also drops lite-07 routes from lite-06 whose carried chain plus publisher exceeds it.
standby = false                                      # Watch a second route per track to fail over past stalled routes or silent publishers.

[cluster.api]
url = "https://api.example.com/peers"                # Live JSON peer list (HTTP(S) or local file).
# root = ["api-ca.pem"]                              # Private CA for API fetches.

[cluster.listen]                                     # Dedicated mTLS-only QUIC port for cluster peers.
bind = "[::]:4443"
cert = ["cluster.pem"]                               # Omit both cert and key to reuse the [listen.tls] pair.
key = ["cluster.key"]
root = ["cluster-ca.pem"]                            # Required. Only this CA admits cluster peers.
max_handshakes_per_source = 4                        # Simultaneous pre-handshake connections per IPv4 or IPv6 /64.

[cluster.lan]                                        # Automatic mDNS peer discovery on a LAN.
enabled = true
# secret = "/etc/moq/cluster.key"                    # Optional 64-hex-char shared secret, for relays only.
# app = "default"
# priority = 0                                       # Route priority (-128..127) for LAN peers.
```

See [Clustering](/bin/relay/cluster).

## \[kixel]

Experimental connections over the draft `kixel-00-wip` protocol, each carrying a peer's MoQ session, its 1:1 byte-stream tunnels and datagram flows, and the tracks it pushes. The protocol changes between releases, so upgrade both ends together. Off by default:

```toml
[kixel]
enabled = true                       # --kixel. Prefer these connections to every MoQ version, on each MoQ listener and to cluster peers.
metadata = { service = "ops" }       # What this relay says of itself on tunnels and flows it dials and tracks it pushes for itself. File only.

[kixel.client]
tunnels = 128                        # Most tunnels each client connection may have open at once of those it dialed, and as many it accepted. One more is refused.
flows = 128                          # The same, for datagram flows.
buffer = "64KiB"                     # Bytes held per tunnel or flow each way while the next hop is slow. Past it a tunnel waits, and a flow loses its oldest datagrams. The link takes from its flows in turn, so one that sends too much loses only its own. Once those waiting hold four times this between them, the ones past an equal share of that lose their oldest too.
pushes = 1024                        # Most tracks each client may push at once, and as many pushed to it. One more is refused.
push_groups = 1024                   # Most groups of them on their way at once, each way. One more gives up the lowest ranked.
push_buffer = "64MiB"                # Bytes held of the latest groups each client pushes.

[kixel.peer]
tunnels = 1024                       # The same, for each connection to another relay.
flows = 1024
buffer = "64KiB"
pushes = 8192
push_groups = 8192
push_buffer = "256MiB"
```

The prefixes a connection accepts or listens at count against `announces` and `announce_bytes` in its `[limits]`.

See [Tunnels](/bin/relay/cluster#tunnels) and [Pushes](/bin/relay/cluster#pushes).

## \[connect]

Settings for outbound cluster and auth dials:

```toml
[connect]
# bind = "[::]:0"                    # Local bind when running without a Tokio QUIC listener (e.g. io_uring).
timeout = "30s"                      # Dial + handshake timeout.
tls.root = ["ca.pem"]                # Custom CAs for cluster dials, not auth (replaces system roots unless system_roots = true).
# tls.system_roots = true            # Keep system roots alongside tls.root.
tls.cert = "relay.pem"               # Client certificate for mTLS. Reloaded on change.
tls.key = "relay.key"
goaway.redirect = "same-host"        # "same-host" (default), "follow", or "ignore".
goaway.handover = "10s"              # Max overlap with the replacement of a draining peer.
```

## \[cache]

```toml
[cache]
capacity = "8GiB"                    # Optional size target ("8GiB", "75%", or "none").
headroom = "10%"                     # Keep this much system/cgroup memory free (default).
duration = "30s"                     # Idle retention window for cached groups.
pins = "1%"                          # Max memory in-process consumers may pin against eviction.
```

By default, the relay dynamically sizes its RAM cache to leave 10% of host (or cgroup) memory free, evicting the stalest groups under pressure while preserving each live track's newest group (bounded per publisher by `limits.client.live_edges`). `capacity` is a target, not a hard limit: live groups, including frames a viewer has yet to take, and groups that consumers pin can exceed it.

## \[stats]

```toml
[stats]
mode = "aggregate"                   # "aggregate" or "off"
```

`stats.mode` (`--stats-mode`, `MOQ_STATS_MODE`) defaults to `aggregate` when `internal.listen` is set and `off` otherwise. Aggregate mode counts traffic on all paths, including `.stats`, under `tier=""` on [`/metrics`](/bin/relay/http#get-metrics). Set `off` to disable traffic collection. The standalone relay publishes no stats broadcasts.

Embedders can leave `stats.mode` unset and pass a `moq_net::stats::Registry` to `Relay::builder(config).with_stats(registry)` or `cluster::Options::with_stats(registry)`. Setting both a mode and a registry fails at load. Use `Registry::aggregate` with `stats::Config::with_exclude` to omit selected prefixes from metering. For per-tier metrics or [stats broadcasts](/concept/stats#relay-broadcasts), use `Registry::new` and drain reports regularly to prune retired entries.

A full registry reserves `--cluster-tier` at startup and each grant's `tier` on first use for the registry's lifetime. Set `moq_net::stats::Config::max_tiers` before creating it (default 64). After the last slot is taken, new tiers are refused as forbidden, including HTTP `403` for `/announced` and `/fetch`. Moving a live session to an unavailable tier on revalidation closes it. The default tier and previously reserved tiers remain usable.

Auth requests and [`/sessions`](/bin/relay/http#get-sessions) use `cluster.node` for `node`, or the empty string when unset. A stats publisher's node name is independent.

## Shutdown

```toml
drain_timeout = "10s"                # Top-level key (--drain-timeout / MOQ_DRAIN_TIMEOUT).
```

On SIGTERM or SIGINT, the relay sends `GOAWAY` to active clients and cluster links so they reconnect elsewhere, waits up to `drain_timeout` for sessions to leave and finish auth `end` reports and for in-flight responses on the public [HTTP](/bin/relay/http#public) listeners to end, then exits. Those responses carry `Connection: close`, or a `GOAWAY` on HTTP/2, so clients reconnect elsewhere. Embedders can finish [stats broadcasts](/concept/stats#relay-broadcasts) during this drain. [`/ready`](/bin/relay/http#public) answers `503` as soon as the drain starts. A second signal exits immediately. On Windows, Ctrl-C, Ctrl-Break, console close, and system shutdown start the same drain, but Windows can terminate the process after about five seconds on console close or system shutdown, before a longer `drain_timeout` or pending auth `end` reports complete.

## \[handoff]

Zero-downtime upgrades on Linux: a newly started relay connects to the socket, takes over all listening ports from the running relay, and serves new connections while the old relay drains its existing sessions. Until the old relay exits, the two link as cluster peers, so a client that ignores `GOAWAY` and stays on the old one still reaches the [cluster](/bin/relay/cluster), and the cluster still reaches it. The new relay serves without waiting for that link, but the old one starts draining only once the link has carried its routes over, or after `drain_timeout`. An upgrade never fails for it: without it, such as when the old relay predates it, such a client may lose the cluster. Embedders publishing stats should give each process a distinct node name during the overlap. Requires `[runtime] workers` set to `"auto"` or a count (tokio or `io_uring`, with Linux defaulting to `"auto"`) and the same OS user, and refuses to start alongside a dedicated `[cluster.listen]` port, which cannot be handed off: drain and restart that relay instead. A build without the `web` feature refuses to take over HTTP or internal listeners because it cannot serve those descriptors. See [Production upgrades](/setup/prod#upgrades) for the systemd drop-in.

```toml
[handoff]
socket = "/run/moq-relay/handoff.sock"
supervise = false
```

## \[log]

```toml
[log]
level = "info"                       # Overridden by RUST_LOG.
format = "text"                      # "text" (default) or "json".
```
