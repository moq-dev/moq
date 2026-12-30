# Migrating moq-relay

How to update your code, invocation, and config for each breaking change, newest first.
Rolling a cluster across a release also follows the [upgrade guide](https://moq.dev/setup/upgrade).

## 0.22 -> 0.23

### Roots and WebSocket settings fail closed

`auth.root` and `cluster.api.root` now require their paired URL to use
`https://`. Remove the root for plaintext, Unix, or local-file endpoints, or
move the endpoint to HTTPS. `web.ws` is unset until explicitly configured and
still defaults to enabled through `resolved_ws()`. An explicit `web.ws` now
requires `web.http.listen` or `web.https.listen`.

### Typed errors from `Cluster::connect`

Change explicit return types from `anyhow::Result<Dial>` to
`Result<Dial, moq_relay::cluster::ConnectError>`. Functions returning
`anyhow::Result` can still use `?`. Match `ConnectError::Draining` and
`ConnectError::Closed` for shutdown refusals and keep a wildcard arm for
other failures. Invalid peers and static configuration errors still surface
during shutdown. Treat `Failed(String)` as diagnostic text only, since it
also covers transient socket errors.

### Stats publishing moves to embedders

Keep only `stats.mode` (`--stats-mode`, `MOQ_STATS_MODE`). Choose `aggregate` for
`/metrics` (the default with `internal.listen`) or `off` (the default without it).
Remove `enabled`, `roots`, `prefix`, `node`, `interval`, `depth`, `linger`, `max_tiers`,
`max_entries_per_prefix` and their flags and environment variables. Aggregate
metrics now include `.stats`. The auth request and `/sessions` use `cluster.node`
or `""` for `node`.

Before mixing 0.22 and 0.23 relays, isolate stats namespaces in grants.
Clients can publish beneath `.stats` if their grants allow it, including on
paths used by 0.22 publishers. Keep media and stats disjoint or exclude
hidden paths from client publish grants with `publish.exclude_hidden = [""]`.

Use `Builder::with_stats(registry)` or `cluster::Options::with_stats(registry)`
instead of `Mode::Full` and the registry, observer and hold hooks. Leave the
mode unset. Configure tier and path limits on `moq_net::stats::Config`. Read
`relay.cluster().stats` instead of `relay.stats()`. Give a full registry a single
regular drainer, such as an [external publisher](https://doc.moq.dev/concept/stats#relay-broadcasts).
Finish that publisher while holding the guard from `Relay::accepted_left()`.

### Linux relay workers default to `auto` ([#13744](https://github.com/moq-dev/moq/issues/13744))

On Linux, an unset `runtime.workers` now defaults to `auto`, serving QUIC from one
`SO_REUSEPORT` worker per core, capped at 256 workers (or 128 when handoff is
enabled). `moq_relay::runtime::Workers::default()` is
`Workers::Auto` on Linux and remains `Workers::Shared` off Linux. A Linux host that
cannot provide reuseport steering fails at startup instead of silently using the
shared runtime. Set the following TOML, `--runtime-workers shared`, or
`MOQ_RUNTIME_WORKERS=shared` to keep the shared runtime.

```toml
[runtime]
workers = "shared"
```

With a served QUIC listener, disable supervised handoff when using this opt-out.
For a file-only configuration, remove `handoff.socket` and set
`handoff.supervise = false`. The packaged systemd handoff drop-in sets
`MOQ_HANDOFF_SOCKET` and `--handoff-supervise`, so remove that drop-in and run
`systemctl daemon-reload`; on NixOS, set `services.moq-relay.handoff = false`.
Handoff requires reuseport workers, so keep `auto` or a worker count on a Linux
host that supports reuseport steering if you need zero-downtime upgrades.

### Boolean flags render as `--flag[=BOOL]`, and their fields are `Option<bool>` ([#14741](https://github.com/moq-dev/moq/pull/14741))

Flags and TOML keys work as before.

Set each variable to exactly `true` or `false`, as `MOQ_QUIC_GSO` already required.
Anything else, such as `1`, `0`, `yes`, `off`, or an empty value, now stops startup. Before, `0`, `no`, `off`, and empty meant off, and any other word meant on.
This applies to `MOQ_CLUSTER_LAN`, `MOQ_CLUSTER_STANDBY`, `MOQ_HANDOFF_SUPERVISE`, `MOQ_KIXEL`, `MOQ_RUNTIME_IO_URING`, `MOQ_RUNTIME_PIN`, and `MOQ_WEB_WS`.

In Rust, these are `None` until set, so a default can be told from a choice: wrap what you assign in `Some`.

| Field | Read it with |
| --- | --- |
| `web.ws` | `web::Config::resolved_ws()` (unset is on) |
| `runtime.io_uring` | `runtime::Config::io_uring()` |
| `cluster.lan.enabled` | `cluster::LanConfig::enabled()` |
| `runtime.pin`, `cluster.standby`, `handoff.supervise` | `unwrap_or_default()` |

### `Config::listen` is `listen::Config` ([#14741](https://github.com/moq-dev/moq/pull/14741))

`[listen]`, its flags, and its variables are unchanged. In Rust, the section flattens two groups:

| Before | After |
| --- | --- |
| `config.listen.bind`, `.tls`, `.tcp`, ... | `config.listen.config.bind`, `.tls`, `.tcp`, ... |
| `config.listen.lb`, `.preferred_v4`, `.preferred_v6` | `config.listen.routing.lb`, `.preferred_v4`, `.preferred_v6` |

## 0.17 -> 0.22

### Grants are prefixes, and QUIC enforces bitrate caps ([#9251](https://github.com/moq-dev/moq/pull/9251), [#7535](https://github.com/moq-dev/moq/pull/7535))

`auth::Granted::{publish, subscribe}` are `moq_auth::Access`, a prefix set (`path`) and an optional `rate` cap, instead of `moq_auth::Patterns`.
Public rules (`--auth-public`, `--auth-public-publish`, `--auth-public-subscribe`, TOML `public*`) refuse a wildcard at startup: write `anon/**` as `anon`, and `**` as the empty prefix `""`.
A token or auth-server grant naming `foo/**` or `**` still reads as that prefix.
A grant may cap a role's bitrate. A QUIC session holds the connection to it through its pacer; a session over any other transport is refused a capped grant rather than served past it.

### Only a cluster link lists hidden routes ([#9055](https://github.com/moq-dev/moq/pull/9055), [#8933](https://github.com/moq-dev/moq/pull/8933))

Only a grant marking a cluster link (`"link": "peer"`, with `"peer": true` beside it while relays before 0.22 run) lists `.`-named routes to a session that did not ask for them.
Have the auth server mark cluster peers (`moq auth serve --mtls-link peer`) before upgrading, or a peer below moq-lite-07 loses those paths.
A certificate-only peer the server does not mark gets `[limits.client]`, not `[limits.peer]`, so it is closed with `TOO_MANY_REQUESTS` past 1000 announced broadcasts.

### Clients are capped by default ([#6535](https://github.com/moq-dev/moq/pull/6535), [#10685](https://github.com/moq-dev/moq/pull/10685))

A client session may announce at most 1000 broadcasts (`limits.client.announces`, `--limits-client-announces`) and hold 256 MiB in the newest groups it publishes (`limits.client.live_edges`); a peer the auth server marks gets `[limits.peer]` (100000 announces, no live-edge bound).
Past the announce limit a session is closed with `TOO_MANY_REQUESTS`. Raise the limits for a client that publishes more.
`live_edges` takes a size such as `"512MiB"`, a percentage of memory, or `"none"` for no bound; a zero is refused.

### The cache keeps 10% of memory free by default ([#9269](https://github.com/moq-dev/moq/pull/9269), [#10685](https://github.com/moq-dev/moq/pull/10685))

With neither `cache.capacity` nor `cache.headroom` set, the cache is no longer unbounded in bytes: it targets 10% of system memory (or the cgroup limit) free, as `headroom = "10%"` does.
Set `cache.headroom = "none"` (`--cache-headroom none`) to keep the released unbounded cache, or set `capacity`.
`capacity` and `headroom` take bytes (`"8GiB"`, or a TOML integer), a percentage, or `"none"`, and a `headroom` that comes to zero bytes stops startup naming `"none"`.
In Rust, `cache::Config::{capacity, headroom}` are `Option<moq_relay::Size>` instead of `Option<String>`: parse one with `"10%".parse::<moq_relay::Size>()?`, or use `Size::NONE` or `Size::from(bytes)`.

### Renamed flags, environment variables, and keys ([#6522](https://github.com/moq-dev/moq/pull/6522), [#6535](https://github.com/moq-dev/moq/pull/6535), [#8924](https://github.com/moq-dev/moq/pull/8924), [#9876](https://github.com/moq-dev/moq/pull/9876))

Each released spelling still parses but stops startup naming its replacement.

| Before | After |
| --- | --- |
| `--listen-quic-lb-id`, `--listen-quic-lb-nonce` (`MOQ_LISTEN_QUIC_LB_*`) | `--listen-lb-id`, `--listen-lb-nonce` (`MOQ_LISTEN_LB_*`); TOML `listen.lb.*` unchanged |
| `--cluster-connect-api` (`MOQ_CLUSTER_CONNECT_API`), `[cluster] connect_api` | `--cluster-api-url` (`MOQ_CLUSTER_API_URL`), `[cluster.api] url` |
| `--cluster-connect-api-tls-root`, `[cluster] connect_api_tls_root` | `--cluster-api-root` (`MOQ_CLUSTER_API_ROOT`), `[cluster.api] root` |
| `--backoff-*` (`MOQ_BACKOFF_*`) | `--connect-backoff-*` (`MOQ_CONNECT_BACKOFF_*`); TOML `[connect.backoff]` unchanged |
| `--goaway-*` (`MOQ_GOAWAY_*`) | `--connect-goaway-*` (`MOQ_CONNECT_GOAWAY_*`); TOML `[connect.goaway]` unchanged |
| `--quic-keep-alive` (`MOQ_QUIC_KEEP_ALIVE`), `quic.keep_alive` | `--quic-ping-interval` (`MOQ_QUIC_PING_INTERVAL`), `quic.ping_interval` |

In Rust, `cluster::Config::{connect_api, connect_api_tls_root}` are `cluster::Config::api` (`api::Config { url, root }`).

### Removed settings ([#6529](https://github.com/moq-dev/moq/pull/6529), [#8023](https://github.com/moq-dev/moq/pull/8023), [#8927](https://github.com/moq-dev/moq/pull/8927), [#9387](https://github.com/moq-dev/moq/pull/9387), [#10685](https://github.com/moq-dev/moq/pull/10685))

- `--cluster-id` (`MOQ_CLUSTER_ID`, `[cluster] id`, `cluster::Config::id`) stops startup: the node ID is random on every start and nothing pins it. A zero-cost cluster link is refused.
- `--connect` and `--connect-token` (`MOQ_CONNECT`, `MOQ_CONNECT_TOKEN`) stop startup on the relay, and `connect.url` and `connect.tokens` are refused as unknown keys: list peers with `--cluster-connect` (`MOQ_CLUSTER_CONNECT`) and give them `--cluster-token` or a `token` on a peer object.
- `--connect-once` (`MOQ_CONNECT_ONCE`, `connect.once`) is an unknown setting: cluster dials always reconnect.
- A cluster peer object's `egress`, in config or an `api.url` response, is refused as an unknown field (`cluster::Peer::{egress, with_egress}` are removed). Delete it; any accepted value equalled `cost`, so routing does not change. On an invalid API response the relay keeps its last good peer list.

### `--cluster-mesh` and `--cluster-linger` are unknown flags (#4818)

Remove the flags, TOML `mesh` and `linger`, and `MOQ_CLUSTER_MESH` / `MOQ_CLUSTER_LINGER`.
The removed environment variables stop startup rather than being ignored.
List every peer with `--cluster-connect` or `--cluster-api-url`.
In Rust, `cluster::Config::mesh` is removed.

### Unknown `MOQ_*` environment variables stop startup ([#6633](https://github.com/moq-dev/moq/pull/6633))

A `MOQ_*` variable moq-relay does not read, such as a misspelling, a removed name, or one meant for another binary, now stops startup with the variable named instead of being ignored.
Remove or rename what the error lists.

### Settings no listener reads stop startup (#5006)

A stream-only relay (TCP or Unix, no `--listen`) refuses the QUIC-only `--listen-preferred-v4` / `-v6` and `--listen-lb-id`.
It also refuses `--listen-tls-cert`, `-key`, or `-generate` unless `--listen-tcp-tls` serves it, and `listen.tls.root` or pinned `tls.peers` unless `--listen-tcp-tls` verifies them.
`--listen-unix-allow-*` needs `--listen-unix-bind`, and `web.https.cert`, `key`, and `root` need `web.https.listen`.
Each used to be ignored: drop it, or add the listener it configures.

### Settings the relay ignored stop startup ([#8224](https://github.com/moq-dev/moq/pull/8224))

- `stats.enabled` on a clustered relay (any of `cluster.connect`, `cluster.api.url`, `cluster.node`, `cluster.lan`) needs `stats.node`; without it every node published the same `<prefix>/node` broadcast.
- `cluster.lan` needs a QUIC listener and a `cluster.node` or generated certificate to advertise.
- `runtime.pin` needs `runtime.workers`, and `runtime.io_uring` needs `listen.bind`.
- `GET /sessions` and `/sessions/revalidate` refuse a repeated filter key instead of keeping the last.

### A QUIC load-balancer nonce needs its server id (#5114)

`listen.lb.nonce` (`--listen-lb-nonce`, `MOQ_LISTEN_LB_NONCE`) without `lb.id` stops startup.
Setting `lb.id` or `lb.nonce` together with `load_balancer` also stops; `lb.id` used to win.
Set `load_balancer`, or `lb.id` alone (nonce 8), or `lb.id` with `lb.nonce`.

### Timeouts say `none` instead of zero ([#9931](https://github.com/moq-dev/moq/pull/9931), [#9876](https://github.com/moq-dev/moq/pull/9876))

`listen.timeout`, `connect.timeout`, and `quic.idle_timeout` (and their `--listen-timeout`, `--connect-timeout`, `--quic-idle-timeout` flags) refuse `0`/`0s` at startup: write `none` to turn one off.
`quic.ping_interval` refuses zero, and unset derives the PING interval from the effective idle timeout (3 s against the 10 s default).
Release's `quic.keep_alive = "0s"` disabled keep-alives, which nothing replaces: leave `ping_interval` unset.

### WebSocket and TCP sessions take `quic.idle_timeout` ([#10130](https://github.com/moq-dev/moq/pull/10130))

A set `quic.idle_timeout` and `quic.ping_interval` now also govern WebSocket, `tcp://`, `tls://`, and `unix://` sessions.
Unset, those keep a 30 s idle timeout, since their probes wait behind TCP's retransmit backoff, and probe a quiet peer every 9 s instead of WebSocket's former 5 s ping.
A relay with `quic.idle_timeout` set below 30 s now closes a silent WebSocket peer sooner; raise it, or leave it unset, if WebSocket clients ride through longer outages.
With `quic.idle_timeout = "none"` on both ends and `quic.ping_interval` unset, a quiet QMux session sends nothing, not even its RTT probe; behind a proxy with its own idle limit (Cloudflare's is about 100 s), expect the proxy to close it.

### Admission runs under the handshake deadline (#5765)

`listen.timeout` now bounds auth admission as part of the handshake, replacing the fixed ten-second admission timeout, so `--listen-timeout none` (`listen.timeout = "none"`) lets admission wait forever; `0s` is refused.
HTTP reads bound admission by the web listener's timeout.
`Auth::admit` no longer times out on its own, so a slow embedded decider no longer refuses after ten seconds: the caller owns the deadline.
Wrap it in `tokio::time::timeout`; dropping the future withdraws the admission from the decider.
Tokens attached in band keep their ten-second bound and are refused as `auth::Error::Unavailable` past it.

### Reconnect bounds of zero ([#8954](https://github.com/moq-dev/moq/pull/8954))

`connect.backoff.max = 0` (`--connect-backoff-max 0`) now retries at once instead of uncapping the delay, and `connect.backoff.timeout = 0` gives up at the first failure instead of retrying forever.
Write `none` for the old meaning, or leave `timeout` unset, since its default already retries forever.

### Smaller default windows and a 1 MiB floor ([#5878](https://github.com/moq-dev/moq/pull/5878), [#7624](https://github.com/moq-dev/moq/pull/7624), [#9329](https://github.com/moq-dev/moq/pull/9329))

`[quic]` defaults to a 4 MiB `receive_window`, `stream_receive_window`, and `send_window`, down from a 64 MiB connection window and the QUIC stack's own stream and send defaults.
Authenticated cluster peers take the new `[limits.peer.quic]` instead, which defaults to a 64 MiB `receive_window` and `send_window`, release's connection window, so peer links carry what they did.
A `receive_window` below 1 MiB (`moq_net::transport::MIN_RECEIVE_WINDOW`), here or in `[limits.peer.quic]`, stops startup; raise it or remove it.
Set `[quic]` larger for a client that must carry more than about 270 Mbps at a 100 ms RTT.
WebSocket, `tcp://`, and `unix://` sessions take the `[quic]` windows and stream count instead of qmux's own, cancel the least urgent stream when incomplete messages fill the window as QUIC does, and peers over them widen to `[limits.peer.quic]`.
An embedder that builds `web::Web` itself passes the relay's `[quic]` with `web::Builder::with_quic`; without it, WebSocket sessions start at the `[quic]` defaults until admitted.
A lite-01/02 peer whose initial announcement set exceeds 1 MiB is refused; it needs lite-03 or later.

### `max_streams = 0` is refused (#5871)

A `[quic]` or `[limits.peer.quic]` `max_streams` of 0 stops startup, since zero streams wedge the connection.
Remove it to keep the default.

### Congestion control is named by algorithm ([#8944](https://github.com/moq-dev/moq/pull/8944))

`quic.congestion_control` (`--quic-congestion-control`, `MOQ_QUIC_CONGESTION_CONTROL`) takes `bbr`, `cubic`, or `unlimited`.
Replace `delay` with `bbr` and `loss` with `cubic`.

### Protocol versions: moq-lite-07 is final, and drafts 14 to 17, 19, and 21 are gone ([#10595](https://github.com/moq-dev/moq/pull/10595), [#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))

The relay offers `moq-lite-07` by default and prefers it, falling back to older moq-lite versions, beside `moq-transport-18`, `-20`, and `-22` (`-23` on request).
A `--listen-version` or `--connect-version` naming `moq-lite-07-wip` or a removed moq-transport draft stops startup: write `moq-lite-07` for the former.
A `moq-lite-07-wip` peer and a `moq-lite-07` peer refuse each other, so upgrade both ends of an opted-in link together; upgrade any peer pinned to a removed draft to one both sides offer before upgrading relays.

### `stats.interval` is a duration (#6472)

`stats.interval`, `--stats-interval`, and `MOQ_STATS_INTERVAL` take a duration such as `"1s"` or `"500ms"` instead of a bare number of seconds, and an interval under 1 ms refuses to start ([#9961](https://github.com/moq-dev/moq/pull/9961)).
Write `interval = 5` as `interval = "5s"`.
In Rust, `stats::Config::interval` is an `Option<moq_tokio::cli::Duration>` (`None` publishes every second).

### `cluster.lan.secret` is a file path only (#5910)

`--cluster-lan-secret`, `MOQ_CLUSTER_LAN_SECRET`, and `[cluster.lan] secret` no longer accept 64 hex characters inline.
Write the hex to a file (`openssl rand -hex 32 > cluster.key`) and pass its path; `LanConfig::secret` is now an `Option<PathBuf>` instead of an `Option<String>`.

### Tiers are metric-safe names (#6778)

`--cluster-tier` and the auth server's grant and refusal `tier` must be `/`-joined segments of ASCII letters, digits, `.`, `_`, and `-`.
The relay refuses to start with any other `--cluster-tier`, and treats a grant naming one as an auth server error; rename such tiers, for example `gold tier` to `gold-tier`.

### Paths with an empty segment are refused ([#6648](https://github.com/moq-dev/moq/pull/6648))

A session dialed at a URL path with a trailing or doubled `/`, such as `/room/` or `/room//cam`, is refused as a bad request instead of collapsed; dial `/room`.
An auth grant whose `root`, `mounts`, `tier`, or `label` has one is refused as forbidden, and `stats.prefix`, `stats.node`, and `--cluster-tier` with one refuse to start.

### Auth `server_name` is the SNI only (#6509)

The auth request's `server_name` no longer falls back to the HTTP `Host` header, `:authority`, or the WebTransport CONNECT host: it is absent over plain `http://` and `ws://` and for an IP-literal dial, while HTTPS and `wss://` report the SNI.
An auth server that scopes tenants by hostname must see them over TLS, and still binds the tenant to the credential.

### WebSocket clients must offer a QMux subprotocol (#6231)

The relay answers a WebSocket upgrade with 400 when its `Sec-WebSocket-Protocol` offers none of the relay's QMux subprotocols, instead of falling back to the legacy `webtransport` format.
Upgrade any client that still speaks only `webtransport` over WebSocket before the relay.

### The iroh transport is removed ([#7345](https://github.com/moq-dev/moq/pull/7345))

The `iroh` feature, the `[iroh]` table, the `--iroh-*` flags, and `Config::iroh` are gone.
An `[iroh]` table is refused as an unknown field, and a `MOQ_IROH_*` variable stops startup like any other unknown `MOQ_*` variable: remove them, and serve clients and cluster peers over QUIC or WebTransport.

### Cargo features are gone ([#8852](https://github.com/moq-dev/moq/pull/8852), [#8853](https://github.com/moq-dev/moq/pull/8853), [#7345](https://github.com/moq-dev/moq/pull/7345))

`noq`, `iroh`, `cluster-lan`, `websocket`, `uds`, `io-uring`, and `qlog` are removed, along with the internal `_quic` and `_uring`: every build serves QUIC, WebSocket, TCP, TLS, Unix sockets, LAN discovery, and qlog, and Linux builds can run io\_uring workers.
Delete them from `features = [...]` and `--features`; `jemalloc` remains. `default-features = false` no longer drops a transport.
A qlog directory gets one file per endpoint instead of one per connection.

### Workers default to unpinned (#5688)

`runtime.pin` defaults to off, so two worker groups on one host no longer crowd onto the first cores.
Set it to keep the old placement.

```toml
[runtime]
pin = true
```

### Key logging is opt-in (#5907)

`SSLKEYLOGFILE` alone no longer writes TLS session secrets.
Add `--quic-keylog` (`MOQ_QUIC_KEYLOG`, `[quic] keylog = true`) to capture them; without `SSLKEYLOGFILE` it stops startup.

### Transport and HTTP cryptography use rind

The relay's QUIC, TLS, and HTTP clients and HTTPS listener use rustls with rind's provider instead of aws-lc-rs.
x86\_64 CPUs without crypto extensions and aarch64 Raspberry Pi 4, CM4, and Zero 2 W remain supported through rind's software paths; aarch64 requires NEON and armv7 remains supported.
No configuration or wire format changes.

### The container image runs unprivileged ([#6774](https://github.com/moq-dev/moq/pull/6774))

The image runs as uid 65532 instead of root.
Make mounted config, certificate, and key files readable by that uid, and to bind a port below 1024 under `--network host` or Kubernetes, add `NET_BIND_SERVICE`, lower `net.ipv4.ip_unprivileged_port_start`, or listen on 1024 or above.

### HTTP endpoints ([#8638](https://github.com/moq-dev/moq/pull/8638), [#9800](https://github.com/moq-dev/moq/pull/9800), [#7776](https://github.com/moq-dev/moq/pull/7776))

- `GET /fetch/<path>?group=N` returns the group whose key is `N`: the timestamp of its first frame in the track's timescale (a moq-lite-05/06 copy keys groups by wire sequence), instead of the group with sequence `N`. Omitting `group` still returns the latest group.
- The internal `GET /sessions` filter takes `prefix=` instead of `path=`, which is refused naming `prefix`. In Rust, `session::Filter::path` is `prefix`.
- The internal `/nodes` endpoint lists every configured outbound peer, not only those with a live session. A peer that is connecting, retrying, or has never connected has an empty `connections` array, so tooling that counts entries as live peers must count those with a nonempty `connections` instead. Each connection adds `transport`, and each peer adds `last_connected_seconds_ago`, null until its first successful connect. A LAN peer is named by its mDNS identity instead of the first address dialed, whose path carried its credential.

### Metrics ([#7752](https://github.com/moq-dev/moq/pull/7752))

`moq_relay_stale_datagrams_total` is removed, and `moq_relay_datagrams_total` counts datagrams rather than groups.
Drop dashboards and alerts on the removed series.

### `Cluster::new` returns a driver and takes its stats config ([#7626](https://github.com/moq-dev/moq/pull/7626), [#7673](https://github.com/moq-dev/moq/pull/7673))

`Cluster::new` returns `(Cluster, cluster::Driver)` and no longer spawns the origin's lifecycle work or the cache governor: nothing runs until the driver is polled.
`Cluster::with_stats` is removed and `stats::Config::build` is private: pass the stats config through `cluster::Options::with_stats` (or the `stats` field), and read the registry from `cluster.stats`.

```rust
// Before
let cluster = Cluster::new(options)?;
let stats = stats_config.build(cluster.origin.clone());
let cluster = cluster.with_stats(stats);

// After
let (cluster, driver) = Cluster::new(options.with_stats(stats_config))?;
tokio::spawn(driver.run());
```

`Relay` polls the driver itself. An embedder keeps it for as long as the cluster serves; dropping it tears the origin down and stops stats publishing.
`Driver::run` returns the first panic among its tasks.
An invalid stats config (zero interval, bad prefix or node) now fails `Cluster::new`, and building stats needs no Tokio runtime.

### Cluster dials build from a template (#5674)

`Relay::client()`, `Cluster::with_client`, and `Cluster::with_client_tls` are removed.
Give the cluster `with_connect(connect, quic)`, which also supplies the client identity for `cluster.api.url` fetches, and build your own `moq_tokio::Client` for other outbound dials.

### `supervise` takes a `Serving` guard (#6144)

`moq_relay::supervise` takes the `shutdown::Serving` from `Observer::serve` in place of the `Observer`.
Take it before the session's SETUP reply, and bound that reply with `Observer::until_deadline`, so the drain waits for the session to report its end but not for a stalled reply:

```rust
let serving = shutdown.serve();
let session = shutdown
	.until_deadline(request.ok())
	.await
	.context("the SETUP reply was still pending at the drain deadline")??;
moq_relay::supervise(session, lease, serving, None).await
```

### Shutdown reports deadline cuts separately from end reports

`shutdown::Observer::drained()` now returns `shutdown::Drained` instead of `()`.
Callers that match its result against `()` should discard it or read the summary.
An embedder's drain alert can page on `forced`: sessions still open at the deadline.
`ending` counts sessions already closed strictly before it but still reporting their end,
and `elapsed` measures the drain itself, even when the first observer arrives later.
Sample `Observer::tally()` or await `Observer::changed()` for the live `Tally { open, ending }`.

`session::View`, `shutdown::Tally`, and `shutdown::Drained` are `#[non_exhaustive]`: read their fields instead of building or exhaustively destructuring them.
`View` adds `closed: Option<kio::clock::Wall>`.
`GET /sessions` omits `closed` while open and includes its Unix seconds timestamp while the session finishes reporting its end.
Refused SETUP replies remain refusals, not forced cuts. No protocol wire change.

### `auth::Lease::new` validates its grant

`auth::Lease::new` returns `Result<Lease, auth::Error>` and refuses a grant `Grant::validate` refuses, as an auth server's answer already was: one that grants nothing, marks a non-peer upstream, revalidates without a bound, names an invalid tier or label, has expired (refused as `Refusal` reason `expired`), or caps a bitrate, which a lease built this way cannot enforce.
Add `?` and fix the grant an embedder builds.

### `moq_net::Path` has no lifetime

`auth::Granted` (formerly `auth::Token`) fields that were `PathOwned` are `moq_net::Path`.
`auth::Granted::new` and `auth::Lease::new` return `Result`, refusing a grant whose root, mount, tier, or label is not a valid path or is longer than `moq_net::Path::MAX_BYTES`.
See moq-net's migration for the rest.

### Typed admission refusals (#5996)

`auth::Error::Refused` now carries the shared `moq_auth::Refusal`.
Pass `auth::Error::Refused(moq_auth::Refusal::default())` to `Admission::refuse` for an unattributed refusal, or set its `reason`, optional verified `root`, and `tier`.
Match `auth::Error::Refused(refusal)` to inspect it; never use the dialed path as refusal attribution.

### Embedding: auth takes the client-CA answer (#4912)

`auth::Config::validate` and `init` take `client_ca: bool`, whether any listener verifies client certificates, and `validate_client_ca` is gone.
Pass `client_ca` to `validate` and delete the `validate_client_ca` call.

### Usage types come from usage-rs 7 (#6060)

The relay's `Args` and `Config` derives now implement usage-rs 7 traits.
A CLI that flattens them depends on `usage-rs = "7"` under its own name: the derives emit `::usage_rs` paths and no longer read `Cargo.toml`.

### Rust API ([#9930](https://github.com/moq-dev/moq/pull/9930), [#6535](https://github.com/moq-dev/moq/pull/6535), [#8088](https://github.com/moq-dev/moq/pull/8088), [#8268](https://github.com/moq-dev/moq/pull/8268), [#8265](https://github.com/moq-dev/moq/pull/8265), [#8919](https://github.com/moq-dev/moq/pull/8919), [#10685](https://github.com/moq-dev/moq/pull/10685))

| Before | After |
| --- | --- |
| `auth::Token`, `Lease::token()` | `auth::Granted`, `Lease::granted()` |
| `Token::peer: bool` | `Granted::link: Option<moq_auth::Link>` |
| `Relay::addr()`; `Relay::quic_addr() -> anyhow::Result<SocketAddr>` | `Relay::quic_addr() -> Option<SocketAddr>` |
| `moq_relay::fetch_group` | removed; fetch through `moq_net` |
| `web::Web::new(auth, cluster, certificates, config).with_versions(..).with_timeout(..).with_shutdown(..).with_sessions(..)` | `web::Builder::new(auth, cluster, certificates, config).with_listen(&listen)?.with_shutdown(..).with_sessions(..).build()` |
| `Config::merge_into(..)` | `Config::merge(&cli_layer)?` |
| `Config::parse_and_merge(args) -> anyhow::Result<Config>` | returns `anyhow::Result<Parsed>`: `Parsed::Run(Box<Config>)` or `Parsed::Answer(String)` for `--help`, `--version`, and completions; it no longer exits (`Config::load` still does) |
| `Connection::run(self) -> anyhow::Result<()>` | `Connection::run(self)` resolves `()` and logs the close itself |
| `moq_relay::uring` (`Workers`) | private; set `runtime.io_uring` (`--runtime-io-uring`) and run through `Relay` |
| `Internal::with_uring` | private |
| `auth::Config::deprecated()` | removed |
| `Cache::duration: Duration` (`Duration::MAX` for none) | `Option<Duration>` |

`Web::with_listen` sets the WebSocket versions, SETUP extensions, and timeout from the relay's `listen::Config` and refuses a zero timeout.
`session::{Filter, Remote, List, Nudged}` are `#[non_exhaustive]`: build a `Filter` from `Filter::default()` and set its fields, and add `..` or `_` to matches and destructuring.

`Cache`, `cluster::Options`, and `auth::Lease` are `Send` but no longer `Sync`.
Each is handed over by value (`Options` to `Cluster::new`, `Lease` to `supervise`); wrap one in a `Mutex` if you shared it by reference across threads.
`Cache` and `Auth` are no longer `UnwindSafe`; wrap a closure that captures one in `std::panic::AssertUnwindSafe` before `catch_unwind`.

### NixOS module

#### `cluster.rootUrl` is `cluster.connect`, a list ([#7343](https://github.com/moq-dev/moq/pull/7343), [#8924](https://github.com/moq-dev/moq/pull/8924))

`services.moq-relay.cluster.rootUrl` (a string) is replaced by `cluster.connect`, a non-empty list of full peer URLs.
Setting `rootUrl` fails evaluation naming `connect`, and an empty list fails too.

```nix
# Before
services.moq-relay.cluster.rootUrl = "https://root:4443";
# After
services.moq-relay.cluster.connect = [ "https://root:4443" ];
```

Release's module passed `rootUrl` as `MOQ_CLUSTER_ROOT`, which the relay never read, so a leaf configured that way did not dial its root; with `connect` it does.

#### `cluster.mode` is removed ([#8854](https://github.com/moq-dev/moq/pull/8854))

Delete `services.moq-relay.cluster.mode`; setting it fails evaluation as an unknown option.
A relay dials peers exactly when `cluster.connect` is set.

#### Leaves no longer sign a cluster token ([#8301](https://github.com/moq-dev/moq/pull/8301))

A leaf with `auth.enable` and no `cluster.tokenFile` used to sign and present `cluster.jwt`; now it presents nothing, and the module warns when `cluster.connect` has no credential.
Issue each relay a certificate from a cluster CA: set `cluster.ca` on every relay peers dial (it needs `auth.enable`), and `cluster.certFile` with `cluster.keyFile` on each dialing relay.
Or keep a token by pointing `cluster.tokenFile` at one the root's auth server verifies.
`certFile` and `tokenFile` are mutually exclusive.

## 0.16 -> 0.17

### Gossip discovery is removed (#4601)

A relay dials only the peers it lists or finds on the LAN, never a URL learned from an announcement, and no longer announces `.internal/origins`.
`--cluster-mesh` and TOML `mesh` are refused by name: list every peer with `--cluster-connect` or `--cluster-connect-api`.
The `/nodes` endpoint lists only peers this relay dialed.

## 0.15 -> 0.16

### 0.14 auth behavior is restored (#4319)

- Removed 0.14 auth settings (`[auth]` `key`, `key_dir`, `auth_api`, `domains`, `mtls_tier`, `[auth.tls]`, their flags and `MOQ_AUTH_*` variables) stop the relay with the replacement named.
- Public and mTLS patterns are rooted at `/`, as in 0.14: `anon/**` admits a client dialed at `/anon`.
- A token's `iss`, `sub`, and `jti` are ignored and `nbf` is enforced; any other claim, `aud` and `cluster` included, refuses the token.
- A relay on `--auth-public` refuses a session presenting a token, including a peer's `cluster.token`, and refuses to start with a client CA.

Replace `key_dir` with `moq auth serve --key-dir keys/` and point `[auth]` `url` at it, such as `http://127.0.0.1:4440`.

## 0.14 -> 0.15

### Flags split by direction

The flags split into `--listen-*` (accepting), `--connect-*` (dialing), and a shared `--quic-*` section.
Environment variables follow the flag (`MOQ_SERVER_BIND` is `MOQ_LISTEN`), and a renamed one is refused with its replacement named.

| Before | After |
| --- | --- |
| `--server-bind` | `--listen` |
| `--server-*`, `--tls-cert`, `--tls-key`, `--tls-generate` | `--listen-*`, `--listen-tls-cert`, `--listen-tls-key`, `--listen-tls-generate` |
| `--client-connect` | `--connect` |
| `--client-*` | `--connect-*` |
| `--client-failover-delay` | `--connect-race` |
| `--client-reconnect=false` | `--connect-once` |
| `--tls-disable-verify`, `--client-tls-disable-verify` | `--connect-tls-insecure` |
| `--server-quic-*`, `--client-quic-*` | `--quic-*`, applied to both directions |
| TOML `[server]`, `[client]` | `[listen]`, `[connect]` |
| TOML `[server.quic]`, `[client.quic]` | `[quic]` |
| TOML `listen`, `connect`, `failover_delay`, `reconnect`, `disable_verify` | `bind`, `url`, `race`, `once` (inverted), `insecure` |
| `--cluster-linger` | removed; a broadcast closes when its last publisher is lost |
| `--cluster-connect host:port` | a full URL, `https://host/?jwt=TOKEN` |

### Auth is one contract (#3688)

The relay asks an auth server per session (`--auth-url`) or applies a static grant (`--auth-public`); exactly one is required.
`--auth-key`, `--auth-key-dir`, `--auth-api`, `--auth-api-mode`, `--auth-public-api`, `--auth-domain`, `--auth-mtls-tier`, and `--auth-tls-*` are gone: run `moq auth serve --key-dir ...` beside the relay and point `--auth-url` at it.
The flag-by-flag mapping is in [Migrating from the relay flags](https://moq.dev/bin/relay/auth#migrating-from-the-relay-flags).
A verified client certificate admits nothing on its own; the auth server grants it.

```bash
moq auth serve --key-dir keys/ --public-publish 'anon/**' --public-subscribe 'anon/**' &
moq-relay --auth-url http://127.0.0.1:4440
```

### Grants are patterns

`anon` is exactly the broadcast `anon`; write `anon/**` for the subtree.
This applies to `--auth-public`, TOML `public`, and `[auth.public]`, which is now `public_subscribe` / `public_publish`.
A public or mTLS pattern with no wildcard refuses to start, naming the subtree to write.
JWT `publish` and `subscribe` claims are patterns too, so a token granting `alice` covers only `alice`.

### Embedding

`Relay` fields are private (#3638): clone the handles you need, such as `relay.cluster().origin.clone()`, mount routes, then call `Relay::run`.
`Cluster::with_cache` moved to `cluster::Options`.
The `quinn` and `quiche` features and the backend setting are gone (#3811).
