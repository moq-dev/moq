---
title: Configuration
description: TOML reference for moq-relay
---

# Configuration

`moq-relay relay.toml`. Every key is also a CLI flag and environment variable
that joins the section and key: `listen.tls.cert` is `--listen-tls-cert` /
`MOQ_LISTEN_TLS_CERT`. The exceptions: `listen.bind` is spelled `--listen` /
`MOQ_LISTEN`.
Precedence is CLI, then env, then file, then defaults.
`moq-relay --help` lists every flag.

## \[listen]

```toml
[listen]
bind = "[::]:443"                    # QUIC (UDP), as --listen. Omit for a stream-only relay.
version = ["moq-lite-05"]            # Restrict accepted versions. Omit for all but moq-lite-08-wip and moq-transport-23.
timeout = "30s"                      # Handshake deadline. "none" waits forever; zero is refused.

[listen.reset]
secret = "/etc/moq/reset.key"        # File holding 64 hex chars. Omit for a random key.

[listen.lb]                          # QUIC-LB: name this relay in its connection IDs.
id = "01"                            # Server ID, hex. The same length on every relay.
nonce = 8                            # Random bytes after it. Default.

[listen.lb.forward]                  # Forward packets that land on the wrong relay to their owner.
bind = "10.0.0.1:4443"               # This relay's forward socket, a specific IP its peers list.
key = "/etc/moq/forward.key"         # File holding 64 hex chars, the same on every relay.
peers = "/etc/moq/peers.toml"        # Server ID to forward socket. Reloaded on change.

[listen.tls]
cert = "cert.pem"                    # Certificate chain and key. Reloaded on change.
key = "key.pem"
generate = ["localhost"]             # Or: a self-signed cert for development.
root = ["peer-ca.pem"]               # Optional: CAs for client certs (mTLS), reported to the auth server. Needs QUIC or tcp.tls.

[listen.tcp]                         # Plaintext qmux over TCP for trusted local workers.
bind = "127.0.0.1:4444"
# tls = true                         # Or: qmux over TLS (tls://) with the listen certificate and client-cert policy.

[listen.unix]                        # Plaintext qmux over a Unix socket, gated by peer credentials.
bind = "/run/moq/internal.sock"
allow.uid = [1001]
```

`timeout` bounds the whole handshake, transport through MoQ SETUP and auth
admission, so a peer that connects and never speaks, or whose admission never
gets an answer, is closed instead of held open by keep-alives. An HTTP read's
admission is bounded by the same value from the request's arrival.

The relay names itself `moq-relay/<v> moq-net-rs/<v>` in its SETUP, on accepted
sessions and cluster dials alike. A client that advertises its own name (moq-lite-05+
or any moq-transport draft) reaches the [auth server](/bin/relay/auth#the-contract)
with it as `implementation`, which is where to count client versions; older clients
arrive without one.

`bind` is the relay's one UDP port. Beside QUIC it carries WebRTC media and SRT
for an [embedder](/bin/relay/#embed) that takes each feed; otherwise that traffic
is dropped, as are STUN Binding queries and anything else. `/metrics` counts the
drops in `moq_relay_demux_dropped_total` by `reason`: `unclaimed` (WebRTC or SRT
with no embedder feed), `overflow`, `stun`, and `unknown`. Not with `runtime.io_uring`, which
serves QUIC alone.

`reset.secret` lets a relay restarted on the same address reset its
predecessor's QUIC connections, so clients reconnect at once instead of
waiting out the idle timeout. Keep it secret, and give it to one relay
only: any holder resets every other holder's connections, so live relays behind
one address would reset each other's clients unless the load balancer routes by
connection ID (`[listen.lb] id`, QUIC-LB), as the two relays of a
[handoff](#handoff) do. Relays on different addresses gain nothing from sharing
it, since a client accepts a reset only from its relay's address.
Create one with `openssl rand -hex 32 > reset.key`.

A setting no configured listener reads stops startup rather than being ignored.
A stream-only relay refuses `preferred_v4`, `preferred_v6`, `lb.id`, and
`reset.secret`, which only QUIC reads, and a `[listen.tls]` `cert`, `key`, or `generate` unless
`tcp.tls` serves it.
The io\_uring runtime refuses `preferred_v4`, `preferred_v6`, and `lb.id`;
use the tokio runtime when the listener needs these settings.
`[listen.lb] nonce` needs an `id` in the same table; unset nonce uses 8.
`unix.allow` needs `unix.bind`.

`[listen.lb.forward]` keeps a connection alive when its packets land on another relay behind
the same anycast address or VIP, after a route change or a rebalance. That relay reads the
server ID in the connection ID and forwards the packet to the owner's forward socket, which
handles it as if the client had sent it there and keeps replying from the shared address.
Handshakes are not forwarded, so the front end must keep each new flow on one relay until it
completes.

The peers file maps each relay's server ID to its forward `bind`, and may list this relay too,
so one file serves the whole cluster:

```toml
"01" = "10.0.0.1:4443"
"02" = "10.0.0.2:4443"
```

A packet for an unlisted server ID is dropped. A forward is accepted only from a listed address
and under the shared `key` (`openssl rand -hex 32 > forward.key`). A changed file replaces the
map; an invalid one is logged and the last valid map kept, or stops startup. Forwarding needs
`lb.id` and all three settings.

## \[quic]

Transport tuning, applied to accepted and dialed connections alike.

```toml
[quic]
congestion_control = "kbr"           # "kbr" (BBR v3 tuned for live media, the default), "bbr", "cubic", or "unlimited".
max_streams = 10000                  # Concurrent streams per connection, bidi and uni; 0 is refused. Default.
# idle_timeout = "10s"               # Drop a connection after this long with nothing on it; "none" never does. Unset: 10s for QUIC, 30s for QMux.
# ping_interval = "3s"               # PING interval; unset derives it from the idle timeout.
gso = true                           # UDP segmentation offload. Default.
mtu_discovery = true                 # Path MTU discovery, falling back to 1200 B. Default.
receive_window = 4194304             # Whole-connection window, in bytes. Default (4 MiB).
stream_receive_window = 4194304      # Per-stream window, in bytes. Default (4 MiB).
send_window = 4194304                # Unacknowledged outgoing data, in bytes. Default (4 MiB).
qlog = "/var/log/moq/qlog"           # Existing directory.
# keylog = "/private/keys.log"       # Explicit secret log path; unset is off.
```

`congestion_control = "unlimited"` runs no congestion control and no pacing. It
is meant for tests and controlled links, where nothing else shares the path.
A Rust application embedding moq-tokio can instead run its own controller by
implementing [`kongest::Factory`](https://docs.rs/kongest) and setting
`moq_tokio::quic::CongestionControl::Custom`; it has no TOML, flag, or
environment form.

Set `keylog` only while debugging, since the file decrypts every captured session.
Tokio and io\_uring open the configured path at initialization. New Unix files are
mode 0600; an existing file readable by group or others is refused without changing
its permissions. `SSLKEYLOGFILE` does not configure native relay logging.

`idle_timeout` is how long a peer that vanished without a close keeps its
sessions, and so its [cluster routes](/bin/relay/cluster#failure-detection).
Both ends use the smaller of their values, so this also bounds the other end.
A set value also governs QMux sessions (WebSocket, `tcp://`, `tls://`,
`unix://`); unset, those keep 30s rather than QUIC's 10s, since their probes
wait behind TCP's retransmit backoff.

`ping_interval` is how long a peer may go unheard before a PING probes it, on
QUIC and QMux alike (each connection probes up to an eighth of it early, so
idle connections don't all probe at once); the peer counts as stale once unheard for twice it. Leave
it unset to derive it from the effective idle timeout (the one both ends settle on,
floored as below): 3/10 of it, so
3s against the 10s default, and shorter against a peer that advertises a
shorter `max_idle_timeout`, down to about one probe timeout on QUIC (the idle
timeout counts as no less than three) and 300ms on QMux. Changing
`idle_timeout` then needs no matching change here. If both ends turn the idle
timeout off (`"none"`), QUIC still probes about every 9s, while a QMux session sends nothing
unless either end sets `ping_interval`, so
behind a proxy with its own idle limit (Cloudflare's is about 100s) expect the
proxy to close quiet WebSocket sessions. Set it for a NAT binding that expires
sooner than the idle timeout, or to learn sooner that a peer went quiet. A
value no shorter than the effective idle timeout could never keep the
connection up, so the derived interval runs instead.

Raise the receive windows when a fat, long path idles below the link rate: a
connection carries at most its window per round trip. The 4 MiB
`receive_window` default carries about 270 Mbps at a 100 ms RTT, plenty for one
viewer or publisher, and bounds how much unread data and incomplete messages
one peer can make the relay buffer. It has to fit the largest unit a session
assembles, one 1 MiB segment, so a smaller value, here or in
`[limits.peer.quic]`, is refused at startup. When incomplete messages fill the
window, the relay cancels the least urgent stream: the lowest subscription
priority, then the group its subscription would deliver last. A group still
waiting for its track's TRACK\_INFO goes first, so that control message always
gets through. WebSocket and TCP sessions cancel the same way; the relay accepts
them at these windows too and widens peers to `[limits.peer.quic]`, and links
it dials take these settings. `stream_receive_window` only paces one stream:
its credit returns as bytes are read, whether or not their message is complete,
so the 4 MiB default caps one group stream at about 270 Mbps at a 100 ms RTT.
Clients and peers share it, so a peer link carries one group stream as fast as
a client connection does. It bounds no memory: the connection's `receive_window`
caps what all of a peer's streams hold together.

<a id="session-and-peer"></a>

## \[limits.client] and \[limits.peer]

Session limits apply separately to each session on every transport. The relay
uses `[limits.peer]` for an admitted grant marked `peer` or `upstream`, including
verified LAN membership, and for links it dials through the cluster. A client
certificate, route hop, or cluster-looking URL alone does not select peer limits.

```toml
[limits.client]
announces = 1000                     # Simultaneous broadcasts or namespaces.
tracks = 1000                        # Simultaneous tracks its listings hold.
announce_bytes = "256KiB"            # Bytes of path its moq-lite-07 announcements name.
live_edges = "256MiB"                # Bytes of live edges its tracks hold; "none" for no bound.

[limits.peer]
announces = 100000
tracks = 100000
announce_bytes = "16MiB"
live_edges = "none"                  # No bound (the default).

[limits.peer.quic]
max_streams = 100000                 # Concurrent QUIC streams per direction.
receive_window = 67108864            # Connection-wide receive window (64 MiB).
send_window = 67108864               # Unacknowledged outgoing data (64 MiB).
# ping_interval = "500ms"            # Probe peer links faster than [quic]'s; unset by default.
```

`[limits.peer.quic]` takes only `max_streams`, `receive_window`, `send_window`, and
`ping_interval`; any other `[quic]` key is refused. They replace the `[quic]` values for a
peer's connection once its grant is known, before the SETUP reply, over QUIC,
WebSocket, or TCP alike. Links the relay dials get them from the handshake on.
A link carrying a whole cluster is then not throttled by `[quic]` limits sized
for one viewer, for example `--limits-peer-quic-max-streams=200000`. The 64 MiB windows carry about 2 Gbps at a 250 ms
RTT and about 5 Gbps at 100 ms; raise both for a busier link. Each peer can
make the relay buffer up to its `receive_window` of unread or incomplete
incoming data, so the peer count times that window bounds that data. A peer's
retained groups are bounded separately by its `live_edges` (no bound by
default), and data sent to it but not yet acknowledged by `send_window`. Peers take the `[quic]` `stream_receive_window`
like every other connection, so one group stream carries at most about 4 MiB per
round trip.

`ping_interval` replaces `[quic]`'s for peer links only, so a cluster can notice a
quiet link sooner without probing every viewer that often. A peer link unheard for
twice the effective interval counts as stale: the relay ranks the routes it learned
there as draining, so subscribers prefer another live path, and restores them once
the peer is heard again. The session stays open until its idle timeout. Every link
that can probe demotes this way, at the derived interval when this is unset. A
qmux-00 link has no PING and never demotes, nor does a QMux link whose idle timeout
both ends turned off with no `ping_interval`, since it sends no probes.

These are the defaults. Each subscription and FETCH holds a stream, as does each
PUBLISH a peer's track listing gets, so `[quic]` or `[limits.peer.quic]`
`max_streams` bounds them, and a peer past it waits rather than fails. The
removed `requests` limit is refused at startup. Size peer limits
for the combined traffic they carry, and use session peak counters to check
announcement and subscription headroom. Exceeding `announces` closes the session
with `TOO_MANY_REQUESTS`; reconnecting with the same load will exceed it again.
`tracks` bounds the tracks a session's track listings hold across every broadcast
listed, apart from `announces`; a listing past it fails alone and the session
stays. Listed tracks once counted against `announces`, so a relay that raised
`announces` for a client listing many tracks should raise `tracks` with it.
`tracks` has no session peak counter yet.
Zero admits no entries of that kind, not unlimited entries.

`announce_bytes` bounds the paths a session's moq-lite-07 announcements name in all.
An announcement may copy most of its path from another the session holds, so a few
bytes on the wire can name a path of up to 4 KiB; past the bound the session closes
with `TOO_MANY_REQUESTS` too. It takes bytes or a percentage of memory; a zero or
`"none"` is refused.

`live_edges` bounds the newest group of every track a session publishes to the
relay. The cache keeps that group whatever its `capacity` or `headroom`, so a
publisher holding many quiet tracks would otherwise hold one group each past
any budget. Past the bound, the session's own live edges are shed in delivery's
priority order: the lowest-priority track first, and among equals the edge that
moved longest ago. Frames viewers already read go before any frame a viewer is
still owed, a compressed track's decoded copies included, except where other
fetches share the group's content: those go with their whole edge. A viewer
reaching a shed frame
meets it as it would any frame the cache dropped; the group's place on the
timeline stays, so live joins land where they did. Another session's edges
are never touched. `"none"` means no bound, and a zero is refused.
The same bound also bills the 5 s floor of recent groups the cache keeps behind
each track the session publishes. A session past it first gives up its floors'
protection, evicting nothing, and only then sheds live edges.
Peers default to none: a peer link carries every publisher behind it, and each
is bounded where it connects.

## \[runtime]

By default one thread reads the UDP socket and a shared worker pool handles
connections. On Linux, QUIC can instead run on single-threaded workers, each with
its own socket on the listen address (`SO_REUSEPORT`), so a connection is
handled start to finish by one worker thread and its packets never cross
threads. `pin = true` also keeps that thread on one core, and needs `workers`.

```toml
[runtime]
workers = 8                          # Single-threaded QUIC workers: "shared" (default), "auto" (one per core), or a count.
pin = false                          # Pin each worker to a core. Off by default.
io_uring = false                     # Drive them with io_uring instead of tokio.
```

Packets are steered by connection ID, so a client that migrates stays with its
worker. Every worker and the TLS stream
listener serve one shared identity, generated or file-backed, so a certificate
rotation reaches them together and `/certificate.sha256` stays accurate.

Pinning is off by default because every relay pins its workers to the same
first cores, so two relays on one host, or one limited to fewer CPUs than the
host has, would crowd onto them. Turn it on for a host the relay has to itself.

`io_uring` additionally needs Linux 6.12+ on a 64-bit x86, ARM, RISC-V,
LoongArch, or POWER CPU; it shares the same reloadable TLS identity and serves
every configured version like the shared runtime. A setting the host cannot deliver refuses to
start rather than being ignored. Linux 6.14 up to the 7.3 fix (backported to
stable kernels) charges io\_uring rings to `RLIMIT_MEMLOCK`: if io\_uring workers
fail to start naming it, raise it (`LimitMEMLOCK=` under systemd).

## \[web]

```toml
[web.http]
listen = "[::]:4443"                 # HTTP: fingerprint, announced, fetch, health.

[web.https]
listen = "[::]:443"                  # HTTPS, the WebSocket fallback, and tls:// with the listen certificate.
cert = "cert.pem"                    # cert, key, and root need listen.
key = "key.pem"

[internal]
listen = "127.0.0.1:9101"            # Unauthenticated /health, /metrics, /nodes, /sessions, POST /sessions/revalidate. Keep private. Defaults stats.mode to aggregate.
```

`listen.timeout` also closes HTTP connections with no complete request in flight,
including HTTPS peers that stall the TLS handshake
and HTTP/2 peers that acknowledge keep-alive PINGs. Active response bodies
keep the connection open; a WebSocket upgrade hands its lifetime to MoQ.

See [HTTP endpoints](/bin/relay/http).

## \[auth]

```toml
[auth]
# Exactly one of these:
url = "http://127.0.0.1:4440/"       # An auth server asked once per session event (`moq auth serve`,
                                     # or your own). https:// presents connect.tls; unix:// is a socket.
# public = "anon"                    # Or a static anonymous grant rooted at /, publish and subscribe alike.
# public_subscribe = ["anon", "demo"] # Or split them; each prefix covers its subtree, "" covers everything.
# public_publish = ["anon"]
```

See [Authentication](/bin/relay/auth).

## \[cluster]

```toml
[cluster]
connect = ["https://us-east.example.com/?cost=10"]   # Peers to dial. ?cost prices the link, or use {url, cost, token, upstream} objects.
node = "https://us-west.example.com/"                 # This relay's own URL.
token = "cluster.jwt"                                 # JWT for dials without an inline ?jwt=.
max_hops = 32                                         # Legacy: longest hop path on moq-lite-03 to 06 (1 to 32).
# standby = "2s"                                      # Watch a second route per track and move off one that stalls, or off a silent publisher, after this duration.

[cluster.api]
url = "https://api.example.com/peers"                  # Live JSON peer list; a local file also works.
# root = ["api-ca.pem"]                               # API server trust, independent from connect.tls.

[cluster.listen]                                      # A QUIC port for peers alone, apart from [listen].
bind = "[::]:4443"
cert = ["cluster.pem"]                                # Served to peers, selected by SNI.
key = ["cluster.key"]
root = ["cluster-ca.pem"]                             # Required: a client without a certificate chaining here is refused.

[cluster.lan]                                         # Find peers on the LAN over mDNS.
enabled = true
# secret = "/etc/moq/cluster.key"                     # Optional: a file holding 64 hex chars.
# app = "default"                                     # DNS-SD subtype; moq-cli shares this name.
```

See [Clustering](/bin/relay/cluster).

## \[connect]

Settings for outbound dials (cluster peers, auth API). Where and with what
credential to dial come from `[cluster]`: `cluster.connect` names the peers, and
`cluster.token` or a peer's `token` its credential. `[connect]` has no `url` or
`tokens` key. Cluster QUIC dials use the Tokio listener's address and port,
so its address family must reach each peer. Set `connect.bind` only without a
Tokio QUIC listener, such as on io\_uring workers without a cluster listener.

```toml
[connect]
timeout = "30s"                      # Dial plus handshake. "none" waits forever; zero is refused.
tls.root = ["ca.pem"]                # Trust these CAs (replaces system roots unless system_roots = true).
tls.cert = "relay.pem"               # Present a client certificate (mTLS to peers and the auth API). Reloaded on change.
tls.key = "relay.key"
goaway.redirect = "same-host"        # How far to trust a draining peer's redirect URI.
goaway.handover = "10s"              # Cap on how long the drained upstream keeps serving.
```

A draining upstream may name a replacement URI. `same-host` follows it only
onto the host already dialed, so a peer can move us between ports and schemes;
`follow` also lets it choose the host, which trusts it not to point us into
the local network; `ignore` keeps the current address. `handover` caps how long
the old connection keeps serving after a GOAWAY; it closes sooner, once the
replacement is up and it carries no subscription or fetch.

## \[cache]

```toml
[cache]
capacity = "8GiB"                    # Target bytes of cached groups and buffered datagrams. "75%" of memory also works.
headroom = "10%"                     # Keep this much system memory free and grow into the rest (the default).
duration = "30s"                     # Set the cache idle window.
pins = "1%"                          # Let in-process consumers pin this much past pressure (the default).
```

With no settings, the relay targets 10% of system memory free (the tightest cgroup
`memory.max` or `memory.high`, such as systemd's `MemoryMax=` or `MemoryHigh=`, when
set on its cgroup or an ancestor). It checks again each time the cache grows by a quarter of the headroom
(between 1 MiB and 64 MiB) and, on Linux with memory pressure stall information
(PSI, unprivileged since kernel 6.5), whenever memory pressure stalls the relay's
cgroup or the host. Where it can't watch its own cgroup's pressure (another OS, or a
cgroup it may not write, such as under systemd's `ProtectControlGroups=yes`), it also
checks every five seconds. A shrink evicts
the stalest cached groups at once, even while publishers are idle. It is a
target, not a hard bound: memory taken outside the cache between checks can
overshoot it, and the newest group of every live track is kept
whatever the target, which each session's `live_edges` limit bounds instead. `headroom` takes bytes or a percentage, and `capacity` also caps
the cache at an absolute size. `headroom = "none"` removes the governor, so the
cache grows without bound unless `capacity` is set: only run that where every
publisher is trusted.

`cache.capacity`, `cache.headroom`, and `limits.{client,peer}.live_edges` take
bytes (`"8GiB"`, `"512MB"`, or a plain number), a percentage of memory (`"10%"`),
or `"none"` for no bound. Zero means zero bytes: `capacity = "0"` targets nothing
past each track's newest group, and a `headroom` or `live_edges` that comes to
zero bytes is refused at startup, so write `"none"` to turn either off.

`capacity` is a byte target, repaid as active publishers write. `duration`
(30s by default) sets the cache idle window. The cache rounds whole milliseconds
up to 100 ms ticks with a 100 ms minimum. With sweeps on schedule, a group can
stay cached for up to twice that window after its last read or write (60s by
default), or 250 ms at the 100 ms minimum. Delayed sweeps can extend retention.
A track's retention is that window, or its max age when shorter.
Idle expiry spares the latest group of a live track and groups reserved for
waiting readers within the byte budget. Tracks keep their advertised max age.
If eviction interrupts a reader mid-group, the relay can fetch the remaining
frames from upstream. The latest group of every track is kept past `capacity`:
whole once it finished, so a new
viewer always gets it, a catalog included. While it is still arriving, it and any
group still being read shed their oldest frames instead. A group the relay can replay
mid-group (an uncompressed one arriving over moq-lite-07 or later, or published here by a
handler that serves a group from any frame, as moq-archive does) sheds what every reader
took first, even before older groups, then what only its fastest reader took. It keeps
about its first megabyte of frames longest, so a new viewer starts from frame 0 at once
while a flight fetches the rest, unless its first frame alone passes 2 MB, which leaves
that viewer waiting on a flight from frame 0. That head goes first on tracks where a new
viewer would ask for a fresh group anyway. Frames a reader
has yet to take within its pacing window always stay. A group arriving over
moq-transport, moq-lite-05, or moq-lite-06, or published by any other writer, cannot be
replayed mid-group, so it stays whole while older groups are evicted first. When the latest groups
alone exceed the target, every older group goes but no viewer is ended for them,
and a viewer that falls behind skips what it missed, since nothing else fits. A
group refetched for a viewer that missed it is kept until that viewer reads it,
one per viewer, while those fit the capacity. Whatever the capacity, a group holds at most its
newest 32 MB. A group it can replay that grew past that, once every reader has left,
keeps only its head and its newest megabyte, as it does under memory pressure at any
size. A reader that reaches a shed frame, such as a late joiner of a long
group, replays it through a flight: a separate copy fetched from the upstream hop
from that frame, paced by its fastest reader and held to its own 32 MB. Readers
asking a few frames apart before the flight starts share it, as do readers within
16 MB of a flight's fastest reader, and a reader leaves its flight for the live copy
once that copy holds its frame within 16 MB of the live reader, which stops the
flight. A group published on this relay leaves riders more room, since its writer runs
only 2 MB ahead. Each hop serves a flight from its own flights in
turn, up to the publisher, which replays only if it serves past groups. A
moq-transport hop replays finished groups and waits for older groups still
arriving to finish. Every supported draft refuses an explicit whole-group FETCH
or a range past the edge of the live group, so live group replay stops there.
On drafts 20, 22, and 23, a Rust publisher can serve a prefix through Largest
Object when the FETCH leaves its end implicit and the track originates here or
arrives over moq-lite. A reader who cannot replay the newest group asks for a
new group on tracks that opt into refresh. Other readers who lose their group
see `Evicted`.

Pressure never evicts a track below a floor: the newest groups behind its live
edge spanning 5 s (never more than the track's retention). Only tracks this relay
originates keep one, those a client or an in-process publisher sends it; a peer's
or upstream's copy can be fetched again. Floors bill the publisher's
`limits.client.live_edges`: a session past it first lets its floors be evicted,
then sheds live edges. With `live_edges = "none"`, floors are kept only while
they fit the target beside everything else pressure keeps. A consumer running in
the relay process (a segmenter, a recorder) can also pin cached groups it still
needs, within `pins` (1% of memory by default; a pin past it is refused, `"0"`
refuses every pin over cached groups, and `"none"` is refused at startup). A pin
lasts until the consumer drops it. Idle expiry (`duration`) still takes floors and
pinned groups as usual (sparing a live track's latest group), so a stalled consumer
holds nothing else past that window. A shrink below
what pressure keeps evicts everything else and waits for pins to drop. The
`moq_relay_cache_pinned_bytes` metric counts live edges, floors, and pins.

While a group has readers, the relay receives at most 16 MB of it past the
fastest one, then stops reading its stream until that reader catches up, so
flow control slows the upstream hop and the publisher. A slower reader is never
waited on: one that trails the fastest by more than the rest of the 32 MB
reaches a shed frame. A group nobody reads keeps arriving and shedding.
A stopped stream keeps its receive credit, so the relay stops reading at most as
many streams per connection as fit in half of its receive window, a stream
window each; past that, groups keep arriving and shedding as if unpaced. At the
defaults that is two streams per client session and eight per peer link.

## \[stats]

```toml
[stats]
mode = "full"                        # Also selected by enabled = true.
prefix = ".stats"                    # The broadcast appears at <prefix>/node/<node>.
interval = "1s"                      # Time between snapshots. Default.
node = "sjc/1"                       # Required for clustered publishing.
depth = 1                            # One bucket track per first N path segments (per tenant).
linger = "5m"                        # Keep an empty bucket's track listed this long. Default.
roots = true                         # Also give each root its own stats under <root>/<prefix>. Default false.
```

For node totals on the internal [`/metrics`](./http#get-metrics) endpoint alone,
set `mode = "aggregate"` (`--stats-mode=aggregate`). It combines all tiers under
the empty label and publishes no broadcast. Omit `enabled` and `roots` in this mode.
It is the default when [`internal.listen`](#web) is set and neither `mode` nor
`enabled` is; only `mode = "off"` (`--stats-mode=off`) skips collection then.

In full mode each node publishes its traffic and session counters as MoQ tracks, split by a
**tier** label from the auth server's grant (`--cluster-tier` for links this
relay dials and LAN peers it admits), which is what makes billing per customer or per region possible.
Each run announces under a fresh [identity](/concept/moq-lite#publisher-identities),
so a restart is a new broadcast at the same path. Each bucket is a
[track](/concept/stats#bucket-tracks) of that broadcast, and one returning after
its linger restarts its counters under a new run id without an announce. The
node's totals count everything since its run began, so billing reads those;
a bucket's per-path traffic and per-label sessions and HTTP requests are for
dashboards. Session counters report how close sessions come to the
per-session limits, past which one is closed with `TOO_MANY_REQUESTS`.
Node totals, bucket totals and prefix tracks report
[publisher timing and viewer lag](/concept/stats#traffic). Ingress timing
requires a timescale, absent on tracks received over `moq-lite-06` or older.
On egress, `interval` sets how often the relay samples each viewer's lag.
Route switches and subscription close also trigger a sample. A shorter
interval captures briefer stalls. Only transports that observe
peer acknowledgments report lag and dropped frames. Prometheus `/metrics`
omits these measurements.
With `roots`, a session also reads its own root's stats at `<prefix>/node/<node>`
under that root with a grant on the root alone, and sees nothing of other roots;
leave it off when a root's members should not see its traffic.
[Stats](/concept/stats#root-broadcasts) describes the paths, tracks, and encodings; read them
with the [`moq-stats`](https://docs.rs/moq-stats) crate.

## Shutdown

```toml
drain_timeout = "10s"                # Top-level key, as --drain-timeout / MOQ_DRAIN_TIMEOUT.
```

The first SIGTERM or SIGINT starts a drain: every session is sent a GOAWAY
asking it to reconnect elsewhere, including any that connect during the drain,
and is force-closed if it is still connected when the window ends. The cluster
links the relay dialed are drained the same way and stop redialing, so a
neighbour hears the relay is draining and moves its routes before the link
closes. A neighbour keeps serving such a link rather than leave it, so the
relay closes the link itself once its accepted connections have left and
nothing reads through it, or at the end of the window, where a link still open
counts as force-closed. Until then the link keeps announcing the broadcasts of
publishers still connected to the relay, so neighbours don't lose them while
those publishers move. Accepted
connections still handshaking or awaiting authorization hold the drain until
they finish, fail, or reach that same deadline, where any still pending is
refused or closed. Public HTTP/1.1 connections hold the drain from TCP accept
through TLS and their first request's headers, including HLS, API, and health
requests. A non-WebSocket first request releases that hold; HTTPS h2 releases at
ALPN because extended CONNECT is disabled. A later WebSocket upgrade on the same
keep-alive connection joins the drain when its headers arrive. The internal
listener is unaffected.

`drain_timeout` is also the grace a session gets when its lease is revoked with
`reconnect` (see [Authentication](/bin/relay/auth#in-process)): it is sent the
same GOAWAY, back to this relay, and closed at the end of the window. At zero
it is closed at once with `GoawayTimeout`, likely before the GOAWAY reaches it.

The relay exits as soon as every admitted connection and dialed link has left, or immediately on
a second signal. When the window ends, it stops waiting for connections still
pending and exits once every session it closed has reported its `end` to the
auth server, each report bounded by that server's request timeout. Once it commits to exit, WebSocket
upgrades receive 503; plain HTTP is served until the public listener stops.
`0` skips the GOAWAY.
Only moq-lite-04+ and moq-transport clients act on a GOAWAY; older ones are
closed when the window ends. An embedder can take over the signals; see
[Embed](/bin/relay/#embed).

An embedder's drain alert can page on the `forced` count returned by
[`Observer::drained`](https://docs.rs/moq-relay/latest/moq_relay/shutdown/struct.Observer.html#method.drained).
It leaves out the dialed links the drain holds to its end, so a routine
restart reports none.
Its `ending` count distinguishes sessions already closed before the deadline
but still reporting their end. The live tally separates open sessions from
that cleanup, and the summary's elapsed time stays the same for late observers.

## \[handoff]

```toml
[handoff]
socket = "/run/moq-relay/handoff.sock"   # Hand every socket to the relay that replaces this one. Linux only.
supervise = false                        # Run under a stand-in main process, for a systemd restart.
```

With `socket` set, a starting relay first connects to it. When a relay already
serves there, the new one takes over every listening socket the old one holds
instead of binding its own: the QUIC port, `[listen.tcp]`, `[listen.unix]`,
`[web]`, and `[internal]`. A listener whose address changed binds
afresh. Once the new relay is ready it takes every new QUIC handshake, and the
old one stops accepting and drains as on SIGTERM ([Shutdown](#shutdown)): its
sessions stay with it until they leave or `drain_timeout` passes. Cluster peers
redial once on that GOAWAY and reach the new relay, so the drain does not wait
on them. A session that stays on the old relay anyway, such as a client that
ignores GOAWAY, loses the routes it shared with those peers once they leave.
Either relay exiting leaves the other's sessions alone, and if one dies without
closing its sessions, the other answers their packets with a stateless reset,
which their clients accept when both relays share `[listen.reset] secret`.

The QUIC port is handed on as a reuseport group with room for two relays, each
steering its own connections by connection ID, so handoff needs
`[runtime] workers` (tokio or io\_uring) and halves the most workers a relay
runs to 128. The new relay serves the old one's worker count, logging a warning
when the config asks for another. A relay still serving beside the one it
replaced refuses a third until that one exits. The QUIC listener is handed on.
Handoff cannot transfer a separate fixed dial socket. Without a Tokio QUIC
listener, including on io\_uring workers, use port 0 for `[connect] bind`.
A fixed port prevents startup with static or API peers and makes
`Cluster::connect` reject new peers. Packets on the QUIC port that
are not QUIC, such as WebRTC, go to the newest relay, so a WebRTC session on the old
relay ends at the handoff.

Both relays name the same node while the old one drains. Each counts the
sessions it serves, and the new one holds back its [stats](#stats) broadcast
until the old one exits. Both must run as the same user. Memory and file
descriptors double while both run. [Production](/setup/prod#upgrades) shows the
systemd unit settings that make a restart a handoff.

## \[log]

```toml
[log]
level = "info"                       # RUST_LOG overrides this.
```

At `info` the relay logs a `listening` record with the bound address for each
QUIC and public `[web]` listener, so a port of `0` reports the port the OS
picked.

```
INFO listening addr=[::]:4443 kind=quic
INFO listening addr=[::]:4443 kind=http
```
