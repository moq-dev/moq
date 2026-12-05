# 0.22 migration ledger: relay, CLI, GStreamer, NixOS, and gateways

Base: published versions on `origin/release` (merge base d0b086e71b). Candidate: HEAD 18ec1af051.

## rs/moq-relay (moq-relay 0.17.18 -> 0.22)

### Corrections to `## Unreleased`

- "A client certificate alone lists no hidden routes (#6509)": lite-07 was finalized as `moq-lite-07` (https://github.com/moq-dev/moq/pull/10595). Replace "a peer below moq-lite-07-wip" with "a peer below moq-lite-07".
- "`Lease::new` validates its grant": release's `Lease::new` returned `Lease`; the entry never says it is now fallible, and it misses the capped-grant refusal. Replace with:
  > `auth::Lease::new` returns `Result<Lease, auth::Error>` and refuses a grant `Grant::validate` refuses, as an auth server's answer already was: one that grants nothing, marks a non-peer upstream, revalidates without a bound, names an invalid tier or label, has expired (refused as `Refusal` reason `expired`), or caps a bitrate, which a lease built this way cannot enforce. Add `?` and fix the grant an embedder builds.
- "Shutdown reports deadline cuts separately from end reports": `session::View`, `shutdown::Tally`, and `shutdown::Drained` are `#[non_exhaustive]` since [#8268](https://github.com/moq-dev/moq/pull/8268), so "add it to struct literals" is wrong. Replace the second paragraph with:
  > `session::View`, `shutdown::Tally`, and `shutdown::Drained` are `#[non_exhaustive]`: read their fields instead of building or exhaustively destructuring them. `View` adds `closed: Option<kio::clock::Wall>`. `GET /sessions` omits `closed` while open and includes its Unix seconds timestamp while the session finishes reporting its end. Refused SETUP replies remain refusals, not forced cuts. No protocol wire change.
- "Transport and HTTP cryptography use rind": rind 0.4 ([#8432](https://github.com/moq-dev/moq/pull/8432)) deleted the CPU check before any release. Replace with:
  > The relay's QUIC, TLS, and HTTP clients and HTTPS listener use rustls with rind's provider instead of aws-lc-rs. x86\_64 CPUs without crypto extensions and aarch64 Raspberry Pi 4, CM4, and Zero 2 W remain supported through rind's software paths; aarch64 requires NEON and armv7 remains supported. No configuration or wire format changes.
- "Built-in ACME is removed ([#7803](https://github.com/moq-dev/moq/pull/7803))": drop. Release never had ACME: [#5858](https://github.com/moq-dev/moq/pull/5858) added it after the release branch and #7803 removed it, and release's NixOS module has no `acme.*`.
- "Stats are configured in `cluster::Options` ([#7673](https://github.com/moq-dev/moq/pull/7673))" and "`Cluster::new` returns a driver to poll ([#7626](https://github.com/moq-dev/moq/pull/7626))": the "Before" block is main's intermediate API, not release's (`Cluster::new` returned `Cluster`, `stats::Config::build(&self, origin)` returned a `moq_stats::Producer`, and `with_stats` took only it). Merge both into one entry:
  > ### `Cluster::new` returns a driver and takes its stats config ([#7626](https://github.com/moq-dev/moq/pull/7626), [#7673](https://github.com/moq-dev/moq/pull/7673))
  >
  > `Cluster::new` returns `(Cluster, cluster::Driver)` and no longer spawns the origin's lifecycle work or the cache governor: nothing runs until the driver is polled. `Cluster::with_stats` is removed and `stats::Config::build` is private: pass the stats config through `cluster::Options::with_stats` (or the `stats` field), and read the registry from `cluster.stats`.
  >
  > ```rust
  > // Before
  > let cluster = Cluster::new(options)?;
  > let stats = stats_config.build(cluster.origin.clone());
  > let cluster = cluster.with_stats(stats);
  >
  > // After
  > let (cluster, driver) = Cluster::new(options.with_stats(stats_config))?;
  > tokio::spawn(driver.run());
  > ```
  >
  > `Relay` polls the driver itself. An embedder keeps it for as long as the cluster serves; dropping it tears the origin down and stops stats publishing. `Driver::run` returns the first panic among its tasks. An invalid stats config (zero interval, bad prefix or node) now fails `Cluster::new`, and building stats needs no Tokio runtime.
- "The iroh transport is removed ([#7345](https://github.com/moq-dev/moq/pull/7345))": release had no `Cluster::with_iroh`. Replace with:
  > The `iroh` feature, the `[iroh]` table, the `--iroh-*` flags, and `Config::iroh` are gone. An `[iroh]` table is refused as an unknown field, and a `MOQ_IROH_*` variable stops startup like any other unknown `MOQ_*` variable: remove them, and serve clients and cluster peers over QUIC or WebTransport.
- "Smaller default receive windows ([#7624](https://github.com/moq-dev/moq/pull/7624))" and "`receive_window` has a floor (#5878)": collapse into the net change from release ([#9329](https://github.com/moq-dev/moq/pull/9329) raised the peer and stream defaults again; release had no `[limits.peer.quic]` or `[peer.quic]`, and no floor beyond non-zero). Replace both with:
  > ### Smaller default windows and a 1 MiB floor ([#5878](https://github.com/moq-dev/moq/pull/5878), [#7624](https://github.com/moq-dev/moq/pull/7624), [#9329](https://github.com/moq-dev/moq/pull/9329))
  >
  > `[quic]` defaults to a 4 MiB `receive_window`, `stream_receive_window`, and `send_window`, down from a 64 MiB connection window and the QUIC stack's own stream and send defaults. Authenticated cluster peers take the new `[limits.peer.quic]` instead, which defaults to a 64 MiB `receive_window` and `send_window`, release's connection window, so peer links carry what they did. A `receive_window` below 1 MiB (`moq_net::transport::MIN_RECEIVE_WINDOW`), here or in `[limits.peer.quic]`, stops startup; raise it or remove it. Set `[quic]` larger for a client that must carry more than about 270 Mbps at a 100 ms RTT.
  > WebSocket, `tcp://`, and `unix://` sessions take the `[quic]` windows and stream count instead of qmux's own, cancel the least urgent stream when incomplete messages fill the window as QUIC does, and peers over them widen to `[limits.peer.quic]`. An embedder that builds `web::Web` itself passes the relay's `[quic]` with `web::Builder::with_quic`; without it, WebSocket sessions start at the `[quic]` defaults until admitted.
  > A lite-01/02 peer whose initial announcement set exceeds 1 MiB is refused; it needs lite-03 or later.
- "`tls://` links verify client certificates ([#7358](https://github.com/moq-dev/moq/pull/7358))": drop. Release has no `tls://` listener or dialer (`listen.tcp.tls` arrived with [#4816](https://github.com/moq-dev/moq/pull/4816) after the release branch); the behavior is new, not a change.
- "`moq_net::Path` has no lifetime": `auth::Token` is `auth::Granted` since [#9930](https://github.com/moq-dev/moq/pull/9930). Replace with:
  > `auth::Granted` (formerly `auth::Token`) fields that were `PathOwned` are `moq_net::Path`. `auth::Granted::new` and `auth::Lease::new` return `Result`, refusing a grant whose root, mount, tier, or label is not a valid path or is longer than `moq_net::Path::MAX_BYTES`. See moq-net's migration for the rest.
- "A client certificate alone lists no hidden routes (#6509)": the flag is wrong and the grant field moved ([#9055](https://github.com/moq-dev/moq/pull/9055), [#8933](https://github.com/moq-dev/moq/pull/8933)). Replace with:
  > Only a grant marking a cluster link (`"link": "peer"`, with `"peer": true` beside it while relays before 0.22 run) lists `.`-named routes to a session that did not ask for them. Have the auth server mark cluster peers (`moq auth serve --mtls-link peer`) before upgrading, or a peer below moq-lite-07 loses those paths. A certificate-only peer the server does not mark gets `[limits.client]`, not `[limits.peer]`, so it is closed with `TOO_MANY_REQUESTS` past 1000 announced broadcasts.
- "`stats.interval` is a duration (#6472)": `stats::Config::build` is private since #7673. Replace the last sentence with:
  > In Rust, `stats::Config::interval` is an `Option<moq_tokio::cli::Duration>` (`None` publishes every second).
- "`receive_window` has a floor (#5878)": drop, collapsed into the window entry above.
- "io\_uring workers start serving separately (#6245)" and "Embedding: io\_uring workers bind from the server config (#5312)": drop both. `moq_relay::uring` is private since [#8088](https://github.com/moq-dev/moq/pull/8088), so `Workers::{serve, spawn, bind}` are not public; the net change is the "Rust API" missing note below.
- "`Accepted` takes any transport's handshake (#6176)": drop. Release had no `Accepted`; on main it exists only behind the unpublished `test-support` feature.
- "Admission runs under the handshake deadline (#5765)": `"0"` no longer disables it ([#9931](https://github.com/moq-dev/moq/pull/9931)). Replace `so "0" also lets admission wait forever` with `so --listen-timeout none (listen.timeout = "none") lets admission wait forever; 0s is refused`.
- "Cluster dials build from a template (#5674)": also missing `Cluster::with_client_tls` ([#6535](https://github.com/moq-dev/moq/pull/6535)). Replace with:
  > `Relay::client()`, `Cluster::with_client`, and `Cluster::with_client_tls` are removed. Give the cluster `with_connect(connect, quic)`, which also supplies the client identity for `cluster.api.url` fetches, and build your own `moq_tokio::Client` for other outbound dials.
- "`max_streams = 0` is refused (#5871)": `[peer.quic]` never shipped (it is `[limits.peer.quic]`). Replace with:
  > A `[quic]` or `[limits.peer.quic]` `max_streams` of 0 stops startup, since zero streams wedge the connection. Remove it to keep the default.
- "Auth roles are patterns": overturned by [#9251](https://github.com/moq-dev/moq/pull/9251) (grants are prefixes) and [#7535](https://github.com/moq-dev/moq/pull/7535) (QUIC sessions enforce caps through the pacer). Replace with:
  > ### Grants are prefixes, and QUIC enforces bitrate caps ([#9251](https://github.com/moq-dev/moq/pull/9251), [#7535](https://github.com/moq-dev/moq/pull/7535))
  >
  > `auth::Granted::{publish, subscribe}` are `moq_auth::Access`, a prefix set (`path`) and an optional `rate` cap, instead of `moq_auth::Patterns`. Public rules (`--auth-public`, `--auth-public-publish`, `--auth-public-subscribe`, TOML `public*`) refuse a wildcard at startup: write `anon/**` as `anon`, and `**` as the empty prefix `""`. A token or auth-server grant naming `foo/**` or `**` still reads as that prefix.
  > A grant may cap a role's bitrate. A QUIC session holds the connection to it through its pacer; a session over any other transport is refused a capped grant rather than served past it.
- "The `noq` cargo feature is `quic`": overturned by [#8852](https://github.com/moq-dev/moq/pull/8852) and [#8853](https://github.com/moq-dev/moq/pull/8853). Replace with:
  > ### Cargo features are gone ([#8852](https://github.com/moq-dev/moq/pull/8852), [#8853](https://github.com/moq-dev/moq/pull/8853), [#7345](https://github.com/moq-dev/moq/pull/7345))
  >
  > `noq`, `iroh`, `cluster-lan`, `websocket`, `uds`, `io-uring`, and `qlog` are removed, along with the internal `_quic` and `_uring`: every build serves QUIC, WebSocket, TCP, TLS, Unix sockets, LAN discovery, and qlog, and Linux builds can run io\_uring workers. Delete them from `features = [...]` and `--features`; `jemalloc` remains. `default-features = false` no longer drops a transport. A qlog directory gets one file per endpoint instead of one per connection.
- "A QUIC load-balancer nonce needs its server id (#5114)": the flags are renamed ([#8924](https://github.com/moq-dev/moq/pull/8924)). Replace the first line with:

  > `listen.lb.nonce` (`--listen-lb-nonce`, `MOQ_LISTEN_LB_NONCE`) without `lb.id` stops startup.

  and `lb_id`/`lb_nonce` with `lb.id`/`lb.nonce` throughout.
- "Settings no listener reads stop startup (#5006)": replace `--listen-quic-lb-id` with `--listen-lb-id` ([#8924](https://github.com/moq-dev/moq/pull/8924)).
- "`--cluster-mesh` and `--cluster-linger` are unknown flags (#4818)": release's Rust `cluster::Config` had a hidden `mesh` field and no `linger`. Replace the last sentence with `In Rust, cluster::Config::mesh is removed.`
- "A route without a publisher keeps hop 0 (#4969)": drop. Hop IDs left the public API ([#8007](https://github.com/moq-dev/moq/pull/8007), [#8293](https://github.com/moq-dev/moq/pull/8293)) and routes carry identities instead ([#9720](https://github.com/moq-dev/moq/pull/9720)); nothing a user configures or reads remains.

### Missing notes

#### Renamed flags, environment variables, and keys ([#6522](https://github.com/moq-dev/moq/pull/6522), [#6535](https://github.com/moq-dev/moq/pull/6535), [#8924](https://github.com/moq-dev/moq/pull/8924), [#9876](https://github.com/moq-dev/moq/pull/9876))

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

#### Removed settings ([#6529](https://github.com/moq-dev/moq/pull/6529), [#8023](https://github.com/moq-dev/moq/pull/8023), [#8927](https://github.com/moq-dev/moq/pull/8927), [#9387](https://github.com/moq-dev/moq/pull/9387))

- `--cluster-id` (`MOQ_CLUSTER_ID`, `[cluster] id`, `cluster::Config::id`) stops startup: the node ID is random on every start and nothing pins it. A zero-cost cluster link is refused.
- `--connect` (`MOQ_CONNECT`, `connect.url`) stops startup on the relay: list peers with `--cluster-connect` (`MOQ_CLUSTER_CONNECT`) and give them `--cluster-token` or a `token` on a peer object.
- `--connect-once` (`MOQ_CONNECT_ONCE`, `connect.once`) is an unknown setting: cluster dials always reconnect.
- A cluster peer object's `egress`, in config or an `api.url` response, is refused as an unknown field (`cluster::Peer::{egress, with_egress}` are removed). Delete it; any accepted value equalled `cost`, so routing does not change. On an invalid API response the relay keeps its last good peer list.

#### Timeouts say `none` instead of zero ([#9931](https://github.com/moq-dev/moq/pull/9931), [#9876](https://github.com/moq-dev/moq/pull/9876))

`listen.timeout`, `connect.timeout`, and `quic.idle_timeout` (and their `--listen-timeout`, `--connect-timeout`, `--quic-idle-timeout` flags) refuse `0`/`0s` at startup: write `none` to turn one off. `quic.ping_interval` refuses zero, and unset derives the PING interval from the effective idle timeout (3 s against the 10 s default). Release's `quic.keep_alive = "0s"` disabled keep-alives, which nothing replaces: leave `ping_interval` unset.

#### WebSocket and TCP sessions take `quic.idle_timeout` ([#10130](https://github.com/moq-dev/moq/pull/10130))

A set `quic.idle_timeout` and `quic.ping_interval` now also govern WebSocket, `tcp://`, `tls://`, and `unix://` sessions. Unset, those keep a 30 s idle timeout, since their probes wait behind TCP's retransmit backoff, and probe a quiet peer every 9 s instead of WebSocket's former 5 s ping. A relay with `quic.idle_timeout` set below 30 s now closes a silent WebSocket peer sooner; raise it, or leave it unset, if WebSocket clients ride through longer outages. With `quic.idle_timeout = "none"` on both ends and `quic.ping_interval` unset, a quiet QMux session sends nothing, not even its RTT probe; behind a proxy with its own idle limit (Cloudflare's is about 100 s), expect the proxy to close it.

#### Reconnect bounds of zero ([#8954](https://github.com/moq-dev/moq/pull/8954))

`connect.backoff.max = 0` (`--connect-backoff-max 0`) now retries at once instead of uncapping the delay, and `connect.backoff.timeout = 0` gives up at the first failure instead of retrying forever. Write `none` for the old meaning, or leave `timeout` unset, since its default already retries forever.

#### Settings the relay ignored stop startup ([#8224](https://github.com/moq-dev/moq/pull/8224))

- `stats.enabled` on a clustered relay (any of `cluster.connect`, `cluster.api.url`, `cluster.node`, `cluster.lan`) needs `stats.node`; without it every node published the same `<prefix>/node` broadcast.
- `cluster.lan` needs a QUIC listener and a `cluster.node` or generated certificate to advertise.
- `runtime.pin` needs `runtime.workers`, and `runtime.io_uring` needs `listen.bind`.
- `GET /sessions` and `/sessions/revalidate` refuse a repeated filter key instead of keeping the last.

#### The container image runs unprivileged ([#6774](https://github.com/moq-dev/moq/pull/6774))

The image runs as uid 65532 instead of root. Make mounted config, certificate, and key files readable by that uid, and to bind a port below 1024 under `--network host` or Kubernetes, add `NET_BIND_SERVICE`, lower `net.ipv4.ip_unprivileged_port_start`, or listen on 1024 or above.

#### Congestion control is named by algorithm ([#8944](https://github.com/moq-dev/moq/pull/8944))

`quic.congestion_control` (`--quic-congestion-control`, `MOQ_QUIC_CONGESTION_CONTROL`) takes `bbr`, `cubic`, or `unlimited`. Replace `delay` with `bbr` and `loss` with `cubic`.

#### moq-transport drafts 14 to 17, 19, and 21 are gone ([#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))

The relay offers `moq-transport-18`, `-20`, and `-22` by default and `-23` on request, beside moq-lite. A `--listen-version` or `--connect-version` naming a removed draft stops startup. Upgrade any peer pinned to a removed draft to one both sides offer before upgrading relays.

#### HTTP endpoints ([#8638](https://github.com/moq-dev/moq/pull/8638), [#9800](https://github.com/moq-dev/moq/pull/9800))

- `GET /fetch/<path>?group=N` returns the group whose key is `N`: the timestamp of its first frame in the track's timescale (a moq-lite-05/06 copy keys groups by wire sequence), instead of the group with sequence `N`. Omitting `group` still returns the latest group.
- The internal `GET /sessions` filter takes `prefix=` instead of `path=`, which is refused naming `prefix`. In Rust, `session::Filter::path` is `prefix`.

#### Metrics ([#7752](https://github.com/moq-dev/moq/pull/7752))

`moq_relay_stale_datagrams_total` is removed, and `moq_relay_datagrams_total` counts datagrams rather than groups. Drop dashboards and alerts on the removed series.

#### Clients are capped by default ([#6535](https://github.com/moq-dev/moq/pull/6535))

A client session may announce at most 1000 broadcasts (`limits.client.announces`, `--limits-client-announces`) and hold 256 MiB in the newest groups it publishes (`limits.client.live_edges`); a peer the auth server marks gets `[limits.peer]` (100000 announces, no live-edge bound). Past the announce limit a session is closed with `TOO_MANY_REQUESTS`. Raise the limits for a client that publishes more.

#### Rust API ([#9930](https://github.com/moq-dev/moq/pull/9930), [#6535](https://github.com/moq-dev/moq/pull/6535), [#8088](https://github.com/moq-dev/moq/pull/8088), [#8268](https://github.com/moq-dev/moq/pull/8268), [#8265](https://github.com/moq-dev/moq/pull/8265), [#8919](https://github.com/moq-dev/moq/pull/8919))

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

### Auto-trait changes

- `Cache` lost `Sync` (and `UnwindSafe`/`RefUnwindSafe`): its new `pub(crate) governor: Option<BoxFuture<'static, ()>>`, the not-yet-running headroom governor ([#5447](https://github.com/moq-dev/moq/pull/5447)), is `Send` only. Intended as a design (the governor moves into the cluster's driver), accidental as a trait loss; documented, not restored (decided 2026-12-01).
- `cluster::Options` lost `Sync`: it holds `Option<Cache>`, same cause; documented.
- `auth::Lease` lost `Sync`: its `refresh::Refresh` ([#5282](https://github.com/moq-dev/moq/pull/5282)) holds `FuturesUnordered` of `Send`-only boxed futures for in-band token renewal. Intended: a lease is owned and polled by its one session; documented.
- `Auth` lost `UnwindSafe`/`RefUnwindSafe`: its decider holds interior-mutable shared state. Intended and harmless; documented.

Add to the Rust API note (decided 2026-12-01: document these, don't restore them):

> `Cache`, `cluster::Options`, and `auth::Lease` are `Send` but no longer `Sync`. Each is handed over by value (`Options` to `Cluster::new`, `Lease` to `supervise`); wrap one in a `Mutex` if you shared it by reference across threads. `Cache` and `Auth` are no longer `UnwindSafe`; wrap a closure that captures one in `std::panic::AssertUnwindSafe` before `catch_unwind`.

### Disposition

- Covered by `## Unreleased` (as corrected above): #9329, #9251, #9055, #8933, #8853, #8852, #8221, #7858, #7873, #7776, #7673, #7345, #7624, #7626, #7535, #6648, #6843, #6778, #6633, #6655, #6448, #5878, #5910, #6060, #5996, #5907, #5872, #5871, #5688, #5223, #5114, #5006, #4912, #4818
- Covered by the Missing notes above: #9930, #9931, #9876, #9800, #9387, #8944, #8919, #8924, #8954, #8927, #8638, #8265, #8268, #8224, #8088, #8023, #7752, #7347, #6753, #6754, #6774, #6529, #6522, #6535, #6245, #5312, #10130
- No note needed:
  - tests or benches only: #9954, #9130, #8910, #8962, #8618, #8276, #8167, #7597, #6996, #7472, #6464, #6171, #6168, #6020, #4917, #4942, #4152
  - internal, or the relay followed a moq-net, moq-tokio, kuic, qmux, or moq-auth API change those guides cover: #9967, #9979, #9996, #9848, #8432, #9770, #9720, #9490, #9467, #9409, #9362, #9386, #9398, #9328, #9150, #9053, #9038, #8987, #8959, #8928, #8912, #8957, #8961, #8731, #8747, #8614, #8375, #8220, #8369, #8371, #8370, #8293, #8300, #8292, #8266, #8247, #8271, #8063, #8229, #8082, #8054, #8007, #8003, #7806, #7678, #7906, #7855, #7729, #7771, #7028, #7489, #7539, #7494, #7360, #7027, #6994, #6950, #7037, #7172, #7046, #7045, #7042, #6956, #6751, #6855, #6744, #6749, #6454, #6498, #6470, #6298, #6482, #6467, #6528, #5926, #5725, #5681, #5664, #5562, #5350, #5083, #5087, #4904, #4982, #4709, #4916, #4180, #4384
  - auth contract, tokens, and handles: moq-auth guide (the relay only verifies): #9919, #9354, #8923, #8516, #8205, #7953, #7211, #6177, #6612, #6109, #5731, #5695, #5697, #3943
  - manifest, docs, or build files only: #9900, #8392, #7607, #7836, #7571, #6602
  - added and removed again after release (`fetch_group` helper, `cluster::Shared`): #9874, #4032
  - stats broadcast layout and naming: moq-stats guide: #9384, #8340, #6428
  - never on release (STUN responder, per-frame signing, in-band AUTH extension, socket endpoints, mesh): #9029, #8855, #8772, #8771, #8741, #8444, #8115
  - never on release (built-in ACME was added after the release branch by #5858): #7803
  - never on release (`tls://` links): #7358, #4816
  - release already required HTTPS for the cluster API and had `auth.root`: #7199
  - hop IDs left the public API; nothing a user sets or reads remains: #6614, #4969
  - `Accepted` was never public on release: #6176
  - moq-lite-06 ALPN added; negotiation is additive: #3939

## nix (NixOS module)

The cut puts this section in `rs/moq-relay/MIGRATE.md`.

### Missing notes

#### `cluster.rootUrl` is `cluster.connect`, a list ([#7343](https://github.com/moq-dev/moq/pull/7343), [#8924](https://github.com/moq-dev/moq/pull/8924))

`services.moq-relay.cluster.rootUrl` (a string) is replaced by `cluster.connect`, a non-empty list of full peer URLs. Setting `rootUrl` fails evaluation naming `connect`, and an empty list fails too.

```nix
# Before
services.moq-relay.cluster.rootUrl = "https://root:4443";
# After
services.moq-relay.cluster.connect = [ "https://root:4443" ];
```

Release's module passed `rootUrl` as `MOQ_CLUSTER_ROOT`, which the relay never read, so a leaf configured that way did not dial its root; with `connect` it does.

#### `cluster.mode` is removed ([#8854](https://github.com/moq-dev/moq/pull/8854))

Delete `services.moq-relay.cluster.mode`; setting it fails evaluation as an unknown option. A relay dials peers exactly when `cluster.connect` is set.

#### Leaves no longer sign a cluster token ([#8301](https://github.com/moq-dev/moq/pull/8301))

A leaf with `auth.enable` and no `cluster.tokenFile` used to sign and present `cluster.jwt`; now it presents nothing, and the module warns when `cluster.connect` has no credential. Issue each relay a certificate from a cluster CA: set `cluster.ca` on every relay peers dial (it needs `auth.enable`), and `cluster.certFile` with `cluster.keyFile` on each dialing relay. Or keep a token by pointing `cluster.tokenFile` at one the root's auth server verifies. `certFile` and `tokenFile` are mutually exclusive.

### Disposition

- Covered by the Missing notes above: #8924, #8854, #8301, #7343
- No note needed:
  - manifest, docs, or build files only: #9996, #9919, #9920, #9924, #9908, #9900, #8432, #9800, #9874, #9797, #9777, #9770, #9714, #9361, #9054, #9053, #8987, #8941, #8947, #8996, #8939, #8957, #8891, #8853, #8852, #8851, #8850, #8855, #8756, #8772, #8771, #8707, #8744, #8741, #7345, #5771, #4288
  - `publicPath` keeps its meaning, now read as a prefix: #9251
  - the module signs its own cluster token with `--unbounded`; no option changed: #8205
  - GitHub runner VM module, not the relay module: #7985, #6198
  - release's module had no ACME options: #7803
  - uniffi-dart build patches: #6720, #6420
  - the module follows the renamed relay keys itself; no option changed: #6535

## rs/moq-cli (moq-cli 0.14.18 -> 0.22)

### Corrections to `## Unreleased`

- "`import --linger` sets how long a finished broadcast stays up": release had no `import rtsp` or `import archive`, and `import rtc` is `import webrtc` ([#8122](https://github.com/moq-dev/moq/pull/8122)). Replace the last sentence with:
  > A reconnect at the same path no longer ends the wait. `import capture` and `import webrtc --connect` refuse `--linger`.
- "`import fmp4` and `import hls` unwrap to Legacy (#6250)": the flag is `--cmaf` ([#6522](https://github.com/moq-dev/moq/pull/6522)); `--passthrough` on `import ts` means something else. Replace `Add --passthrough to keep publishing CMAF.` with `Add --cmaf to keep publishing CMAF.`
- "`export archive` records a prefix (#6160)": drop. Release has no `export archive` or `import archive` subcommand; both are new.
- "`--listen-timeout` bounds admission (#5765)": `0s` is refused since [#9931](https://github.com/moq-dev/moq/pull/9931). Replace `and 0s waits on it forever` with `and --listen-timeout none waits on it forever`.
- "`--epoch` is removed (#5967)": drop. `--epoch` was added after the release branch ([#4969](https://github.com/moq-dev/moq/pull/4969)) and removed before any release; release users had `--hop`, covered by its own entry.
- "A fixed `--connect-bind` refuses a WAN cluster (#5674)": `--cluster-connect-api` is `--cluster-api-url` ([#8924](https://github.com/moq-dev/moq/pull/8924)). Replace `--cluster-connect-api` with `--cluster-api-url`.
- "`--max-age` on fMP4, H.264, H.265, and RTMP exports is `--max-delay`" and "`moq export ts`, `flv`, and `mkv` take `--delay` (#4645)": `export rtmp` takes `--delay`, not `--max-delay` ([#6522](https://github.com/moq-dev/moq/pull/6522)). Replace both with:
  > ### Export staleness flags are `--max-delay` and `--delay` ([#4645](https://github.com/moq-dev/moq/pull/4645), [#4917](https://github.com/moq-dev/moq/pull/4917), [#6522](https://github.com/moq-dev/moq/pull/6522))
  >
  > `moq export fmp4`, `h264`, and `h265` rename `--max-age` to `--max-delay`. `moq export ts`, `flv`, `mkv`, and `rtmp` rename it to `--delay`: each frame is written that long after its decode time instead of dropping frames older than it. The old spelling stops the run naming its replacement. `moq import --max-age` is unchanged: it is the publisher's retention.
- "`--hop` is removed (#4969)": `--cluster-id` is gone too ([#8023](https://github.com/moq-dev/moq/pull/8023)), and `--origin` went with `--hop`. Replace with:
  > Remove `--hop`, `--origin`, and `MOQ_HOP`: each independent publisher now mints its own identity. Redundant importers switch as a restart; use `export ts --stitch` to follow them. Nothing pins a cluster node ID any more.
- "Settings no listener reads stop startup (#5006)": the load-balancer flags are renamed ([#8924](https://github.com/moq-dev/moq/pull/8924)). Replace `` `--listen-quic-lb-nonce` needs `--listen-quic-lb-id`. `` with `` `--listen-lb-nonce` needs `--listen-lb-id`. ``
- "The `noq` cargo feature is `quic`": overturned by [#8852](https://github.com/moq-dev/moq/pull/8852), [#8853](https://github.com/moq-dev/moq/pull/8853), and [#8122](https://github.com/moq-dev/moq/pull/8122). Replace with:
  > ### Transport Cargo features are gone ([#8852](https://github.com/moq-dev/moq/pull/8852), [#8853](https://github.com/moq-dev/moq/pull/8853), [#7345](https://github.com/moq-dev/moq/pull/7345), [#8122](https://github.com/moq-dev/moq/pull/8122))
  >
  > `noq`, `iroh`, `cluster-lan`, `websocket`, `qlog`, and `rtc` are removed: every build serves QUIC, WebSocket, TCP, TLS, LAN discovery, qlog, and WebRTC. Delete them from `--features` when building from source. Default builds add `nvidia`, `v4l2`, `vaapi`, `s3`, `gcs`, and `azure`; `openh264` stays opt-in.

### Missing notes

#### Renamed subcommands ([#9129](https://github.com/moq-dev/moq/pull/9129), [#8122](https://github.com/moq-dev/moq/pull/8122), [#8949](https://github.com/moq-dev/moq/pull/8949))

| Before | After |
| --- | --- |
| `moq import avc3` | `moq import h264` |
| `moq import rtc`, `moq export rtc` | `moq import webrtc`, `moq export webrtc` |

`rtc` stops the run naming `webrtc`. The gateway endpoints (`rtmp`, `srt`, `webrtc`) keep their `--listen` and `--connect` flags.

#### Shared transport flags renamed or removed ([#6522](https://github.com/moq-dev/moq/pull/6522), [#6529](https://github.com/moq-dev/moq/pull/6529), [#8023](https://github.com/moq-dev/moq/pull/8023), [#8924](https://github.com/moq-dev/moq/pull/8924), [#8944](https://github.com/moq-dev/moq/pull/8944), [#9876](https://github.com/moq-dev/moq/pull/9876), [#9931](https://github.com/moq-dev/moq/pull/9931))

Each released spelling below still parses but stops startup naming its replacement, unless marked removed.

| Before | After |
| --- | --- |
| `--listen-quic-lb-id`, `--listen-quic-lb-nonce` | `--listen-lb-id`, `--listen-lb-nonce` |
| `--cluster-connect-api`, `--cluster-connect-api-tls-root` | `--cluster-api-url`, `--cluster-api-root` |
| `--backoff-*` | `--connect-backoff-*` |
| `--goaway-*` | `--connect-goaway-*` |
| `--quic-keep-alive` | `--quic-ping-interval` (zero refused; unset derives it from the idle timeout) |
| `--connect-once` | removed; dials always reconnect |
| `--cluster-id` | removed; the node ID is random on every start |
| `--quic-congestion-control loss`, `delay` | `cubic`, `bbr` (`unlimited` is new) |
| `--listen-timeout 0s`, `--connect-timeout 0s`, `--quic-idle-timeout 0s` | `none` (zero is refused) |

The matching `MOQ_*` variables follow the flags. Release's `--quic-keep-alive 0s` disabled keep-alives, which nothing replaces. moq-transport drafts 14 to 17, 19, and 21 are gone ([#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754)): a `--listen-version` or `--connect-version` naming one stops startup.

#### `export hls` takes `--hls-listen` and `--hls-tls-*` ([#6522](https://github.com/moq-dev/moq/pull/6522), [#6777](https://github.com/moq-dev/moq/pull/6777), [#8268](https://github.com/moq-dev/moq/pull/8268))

| Before | After |
| --- | --- |
| `export hls --listen` | `export hls --hls-listen` (default `[::]:8089` unless `--output` records to a directory) |
| `export hls --listen-tls-cert`, `-key`, `-generate`, `-root` | `--hls-tls-cert`, `-key`, `-generate`, `-root` |
| `MOQ_LISTEN_TLS_*` for the HLS server | `MOQ_HLS_TLS_*` |

`MOQ_LISTEN_TLS_*` now configures only the MoQ listener, so a deployment that set it for HLS serves HLS without TLS until it is renamed.

#### `--catalog-format hangz` is removed ([#7046](https://github.com/moq-dev/moq/pull/7046))

`--catalog-format` takes `hang` or `msf`; `hangz` is refused. A track name carries one encoding, so read the `hang` catalog.

#### Exports refuse selection flags they ignore ([#4873](https://github.com/moq-dev/moq/pull/4873), [#7261](https://github.com/moq-dev/moq/pull/7261))

`moq export ts`, `hls`, `rtmp`, `srt`, and `webrtc` refuse `--video-name`, `--video-codec`, `--audio-name`, and `--audio-codec` instead of ignoring them, and `export h264`/`h265` refuse the audio ones. `export flv` now applies them. Drop the flags those exports refused.

#### Capture selects media with `--video` and `--audio` ([#7261](https://github.com/moq-dev/moq/pull/7261), [#7188](https://github.com/moq-dev/moq/pull/7188), [#7238](https://github.com/moq-dev/moq/pull/7238))

`import capture --no-video` and `--no-audio` are `--video off` and `--audio off`. Capture now encodes video while publishing (`--video on`, the default) instead of only while a viewer subscribes; pass `--video demand` for the old behavior. Audio defaults to `demand`: it captures continuously and encodes the retained PCM when a viewer subscribes.

#### `moq auth` ([#8205](https://github.com/moq-dev/moq/pull/8205), [#8846](https://github.com/moq-dev/moq/pull/8846), [#9251](https://github.com/moq-dev/moq/pull/9251), [#9354](https://github.com/moq-dev/moq/pull/9354), [#9800](https://github.com/moq-dev/moq/pull/9800), [#9919](https://github.com/moq-dev/moq/pull/9919), [#9930](https://github.com/moq-dev/moq/pull/9930))

- `auth sign` writes `exp` one hour out by default; pass `--ttl` for another lifetime, or `--unbounded` for a token that never expires.
- `auth serve --listen-public` is removed: pass `--listen-secret FILE`, a file holding the secret relays send as the HTTP Basic password (`--auth-url https://relay:<secret>@host/`). A non-loopback `--listen` needs it.
- `auth serve --limit-token` and `--limit-remote` are `--limits-token` and `--limits-remote`.
- Rules are path prefixes: write `--publish anon` for `anon/**`, and `--publish ''` for `**`, in `auth sign`, `auth generate`, and `auth serve`. A wildcard is refused.
- `auth sessions` and `auth revalidate` take `--prefix` instead of `--path`.
- `--revalidate` below one second is refused.
- `auth verify` prints the grant as JSON instead of Rust `Debug` output; parse it as JSON.

#### `fetch --group` takes a group key ([#8638](https://github.com/moq-dev/moq/pull/8638))

`moq fetch --group N` fetches the group whose key is `N`, the timestamp of its first frame in the track's timescale (a moq-lite-05/06 copy keys groups by sequence), instead of the group with sequence `N`. Omit it for the latest group.

#### An unreachable relay at startup exits ([#8478](https://github.com/moq-dev/moq/pull/8478))

`moq --connect` exits with the error when its first dial fails, instead of retrying until the relay appears; reconnects after a session was established still retry. Have your supervisor restart it, or start it after the relay.

### Auto-trait changes

None (binary crate).

### Disposition

- Covered by `## Unreleased` (as corrected above): #9385, #8853, #8852, #8851, #7345, #6648, #6633, #6656, #6636, #6250, #5910, #5907, #5771, #5872, #5553, #5309, #5147, #4645, #4969, #5006, #4917, #4912
- Covered by the Missing notes above: #9919, #9930, #9931, #9876, #9800, #9354, #9251, #9129, #8949, #8924, #8846, #8638, #8268, #8205, #8023, #8122, #7238, #7261, #7188, #7164, #7046, #6753, #6777, #6529, #6522, #4873
- No note needed:
  - internal; moq-cli followed a library API change, with no flag, environment variable, or output change: #9954, #9967, #9979, #9923, #9848, #8432, #9875, #9847, #9719, #9794, #9797, #9807, #9720, #9633, #9529, #9490, #9409, #9362, #9316, #9281, #9284, #9265, #9196, #9130, #9150, #9151, #9054, #9053, #8951, #9041, #8984, #8938, #8997, #8928, #9000, #8946, #8919, #8916, #8939, #8910, #8935, #8940, #8977, #8962, #8961, #8907, #8960, #8744, #8742, #8747, #8722, #8614, #8588, #8395, #8375, #8220, #8372, #8276, #8292, #8298, #8266, #8299, #8247, #8272, #8269, #8229, #8088, #8121, #7981, #7806, #7942, #7858, #7678, #7736, #7873, #7856, #7729, #7652, #7725, #7706, #7597, #7626, #7489, #7571, #7311, #7360, #6996, #7324, #7027, #7376, #6994, #7156, #7192, #7172, #6783, #6843, #6752, #6751, #6806, #6744, #6778, #6464, #6496, #6612, #6653, #6517, #6138, #6470, #6298, #6526, #6535, #6475, #6426, #6168, #6054, #6142, #6253, #6245, #5678, #5849, #6060, #5924, #5725, #5731, #5795, #5815, #5681, #5687, #5632, #5562, #5561, #5311, #5288, #5083, #5252, #5087, #5082, #4978, #4987, #4909, #4942, #4180, #4818, (no PR: "feat(video,audio)!: settle the capture h..."), (no PR: "feat(moq-mux)!: importers publish stream..."), #4384, #4184
  - `export archive`/`import archive` never released: #9924, #8932, #6262, #6160, #5720, #4822, #4034
  - Cargo manifest only (C bindings and features never released, or unchanged defaults): #9900, #8941, #7607, #6454, #5664, #4288
  - never released (socket endpoints, `moq auth mesh`, `import --hls`, `export ts --sync`): #9029, #8756, #8772, #8741, #7884, #7883, #6937, #6554
  - auth contract changes: moq-auth guide; new `moq auth` flags are additive: #9001, #8933, #7953, #6448, #5697, #3943
  - tests or benches only: #8369, #8063, #7239, #5930, #4904
  - device variables `MOQ_VAAPI_DEVICE`, `MOQ_V4L2_*` read as before: #8305
  - `moq ls` never released; `moq announced` and `moq repair` are new: #7560, #4877, #4032
  - manifest, docs, or build files only: #6624
  - `--epoch` never released: #5967

## rs/moq-gst (moq-gst 0.4.28 -> 0.22)

api-diff reports `unchanged` because the plugin's Rust surface is only its registration; the element and pad properties below changed.

### Missing notes

#### `tls-disable-verify` is `connect-tls-insecure` ([#9360](https://github.com/moq-dev/moq/pull/9360))

`moqsink` and `moqsrc` rename the property; the old name is unknown, so a pipeline setting it fails to build. Replace `tls-disable-verify=true` with `connect-tls-insecure=true`.

#### `quic-keep-alive` is `quic-ping-interval` ([#9876](https://github.com/moq-dev/moq/pull/9876), [#7449](https://github.com/moq-dev/moq/pull/7449), [#7347](https://github.com/moq-dev/moq/pull/7347))

`moqsink` and `moqsrc` replace `quic-keep-alive` (milliseconds, default 3000, `0` disabled keep-alives) with `quic-ping-interval` (milliseconds). Its default, and `0`, derive the interval from the idle timeout (3 s against the 10 s default), so QUIC keep-alives can no longer be turned off. Over the WebSocket fallback, `connect-idle-timeout=none` and `quic-ping-interval=0` send nothing to a relay that also has no idle timeout and leaves `quic.ping_interval` unset. Rename the property, or drop a `quic-keep-alive=0`.

#### `quic-idle-timeout` becomes `connect-idle-timeout` ([#10412](https://github.com/moq-dev/moq/pull/10412))

Replace `quic-idle-timeout=15000` with `connect-idle-timeout=15000ms` or `connect-idle-timeout=15s`. Replace `quic-idle-timeout=0` with `connect-idle-timeout=none` to disable the local timeout. Omit the property to keep the transport defaults (10 s for QUIC, 30 s for WebSocket). An explicit duration applies to both transports.

GObject applications must use the new name and read and write it as a nullable string. In C, use a `gchar *` result with `g_object_get()`, free it with `g_free()`, and pass a string or null to `g_object_set()`. GLib rejects the old name before reading the argument.

#### The `encoder` pad property is removed ([#6595](https://github.com/moq-dev/moq/pull/6595))

`moqsink` request pads no longer have `encoder`; a pipeline setting `encoder=true` on a pad fails. Drop it: catalog jitter and delay are measured from frame timestamps, so a local encoder needs no hint.

#### `moqsink` holds EOS for `linger` ([#6636](https://github.com/moq-dev/moq/pull/6636))

At end of stream `moqsink` keeps the finished broadcast up for its new `linger` property (milliseconds, default 30000) so late subscribers get the tail, and posts EOS only after it. A pipeline waiting on EOS to exit now waits 30 s more: set `linger=0` to close at once.

#### An unreachable relay at startup is an error ([#8478](https://github.com/moq-dev/moq/pull/8478))

`moqsink` and `moqsrc` post an ERROR when their first connect fails, instead of retrying until the relay appears. Reconnects after a session was established still retry. Start the pipeline once the relay is reachable, or restart it on that error.

### Auto-trait changes

None.

### Disposition

- Covered by `## Unreleased` (as corrected above): #7942, #5907
- Covered by the Missing notes above: #10412, #9876, #9360, #8478, #7449, #7347, #6636, #6595
- No note needed:
  - internal; element and pad properties unchanged: #9967, #9979, #9923, #9924, #9931, #9848, #9875, #9800, #9719, #9794, #9807, #9770, #9714, #9720, #9633, #9529, #9490, #9409, #9316, #9281, #9251, #9130, #9150, #9129, #9054, #9038, #8984, #8955, #8946, #8910, #8977, #8961, #8954, #8960, #8638, #8618, #8588, #8395, #8375, #8220, #8369, #8276, #8371, #8292, #8298, #8247, #8270, #8063, #7806, #7678, #7736, #7864, #7729, #7652, #7345, #7597, #7489, #7360, #7027, #6994, #7172, #6937, #6843, #6752, #6464, #6496, #6612, #6298, #6526, #6482, #5678, #5930, #5725, #5681, #5664, #5562, #5311, #5288, #5350, #4822, #4917, #4708, #4242
  - manifest, docs, or build files only: #9996, #9900, #8852, #7607, #4032
  - additive properties (`track-demand`, `connect-*`, `quic-keylog`, `max-delay`, `cache-expiry`): #9970, #7734, #6529, #6522
  - tests or benches only: #8266
  - `connect-version` is new; release had no version property to name a dropped draft: #6753

## rs/moq-hls (moq-hls 0.5.25 -> 0.22)

### Corrections to `## Unreleased`

- "Shared unsupported CPU error": drop. rind 0.4 ([#8432](https://github.com/moq-dev/moq/pull/8432)) deleted `UnsupportedCpu` and `cpu::check`; release had no such variant and HEAD has none.
- "HTTP HLS lists includes without starting their media": the URL token is the publisher identity's ([#9720](https://github.com/moq-dev/moq/pull/9720)), and `Route`/`Resource` moved to `export` ([#6517](https://github.com/moq-dev/moq/pull/6517)). Replace the third paragraph's URL and type names with:
  > Their URLs carry both identity tokens:
  > `@{token}/include/{id}/{kind}/{rendition}/@{include-token}/...`.
  > `export::Route::include` (an `Option<export::Include { id, token }>`) identifies that include; the `Resource`'s `token` still names the parent broadcast's identity. Embedders using `Server::respond` need no routing change.
- "`Broadcaster::new` returns a cloneable handle and its `Driver`" and "`Broadcaster::new` is synchronous": one net change from release's `async fn new(..) -> Result<Arc<Broadcaster>>`. Merge the second into the first, replacing its opening sentence with:
  > `Broadcaster::new(source, config)` no longer awaits or fails, and returns `(Broadcaster, Driver)` instead of `Result<Arc<Broadcaster>>`: drop the `.await?`. `Server::broadcaster` returns `Option<Broadcaster>`. A rendition whose sibling broadcast ends now ends its playlist instead of rebinding to a replacement.
- "Renditions number their media on the join interval": release had no `Rendition::hls()` or `Error::TimelineFailed`, and `Rendition::interval()` is not public. Replace the third and fourth sentences with:
  > `Rendition::track()` names the media track it reads. A failed media track reports `Error::MediaFailed { track, source }`.
- "Rendition URLs name the publisher instance": instances are identities ([#9720](https://github.com/moq-dev/moq/pull/9720)) and the route types live in `export` ([#6517](https://github.com/moq-dev/moq/pull/6517)). Replace with:
  > ### Rendition URLs name the publisher identity
  >
  > `Server` follows each identity that takes over a broadcast, and every URL the master playlist and DASH manifest list now sits under that identity's token: `/{broadcast}/@{token}/{kind}/{rendition}/...` instead of `/{broadcast}/{kind}/{rendition}/...`, where the token is `export::token(identity)`. `server::Route` and `server::Resource` are `export::Route` and `export::Resource`; `Route::parse` refuses the old layout, `Route::broadcast` is a `moq_net::Path`, and `Resource::{Media, Init, Segment}` carry the `token` they name. An embedder that answers through `Server::respond` needs no change; one that routes rendition URLs itself must percent-decode the token after splitting the `@{token}` segment from the path.
- "Segment requests carry a timeline reference": `segment(tag, n)` was itself replaced ([#6517](https://github.com/moq-dev/moq/pull/6517)). Replace with:
  > `export::Rendition::segment(n)` is `segment(&segments::Id)`, and `Rendition::init()` is `init(hash)`. Take both from the request: `export::Route::parse` yields `Resource::Segment { segment, .. }` and `Resource::Init { hash, .. }`. Media playlist segment URIs gain a tag before the number, after any generation prefix: `seg/{n}.m4s` becomes `seg/{tag}.{n}.m4s`, and DASH addresses segments as `seg/{tag}.t{pts}.m4s`.
- "HLS import unwraps fMP4 to Legacy (#6250)": the field is `import::Config::cmaf` ([#8088](https://github.com/moq-dev/moq/pull/8088)). Replace `Set import::Config::passthrough` with `Set import::Config::cmaf`.
- "An ended playlist ends the import": the snippet uses `import` after `finish` consumed it and drops the `Finished` handle. Replace the snippet with:
  > ```rust
  > import.run().await?;
  > let finished = import.finish()?;
  > moq_mux::Linger::new([broadcast], finished, moq_mux::Linger::DEFAULT).wait().await;
  > ```
- "A timestamp rewind ends the import (#6426)": `Error::Rewind` was folded into `Error::Decode` ([#9041](https://github.com/moq-dev/moq/pull/9041)). Replace `fail with the new Error::Rewind` with `fail with the new Error::Decode { rendition, source }`.
- "A failed timeline fails its listings": release had no `Error::RangeUnavailable` and HEAD's `Rendition::playlist` takes no range. Replace the third sentence with:
  > `Rendition::playlist` fails the same way.
- "Playlists take an optional range (#5705)": drop. [#6517](https://github.com/moq-dev/moq/pull/6517) removed the range again; `playlist(query)` is release's signature.
- "Playlists are bounded (#4978)": `Config::history` was removed again ([#6517](https://github.com/moq-dev/moq/pull/6517)). Replace with:
  > Every rendition's playlist lists a capped window: `export::Config::window` of media, and never more than 256 segments, for durable timelines too. `master.m3u8` lists a video rendition only once a segment starts at a sync point, and answers 404 until one can start.

### Missing notes

#### Recording cursors fail instead of ending short ([#6600](https://github.com/moq-dev/moq/pull/6600))

`export::renditions::Consumer::next` returns `Result<Option<Event>>` instead of `Option<Event>`: write `while let Some(event) = cursor.next().await? { .. }`. Finalize a recording only after the rendition cursor and every segment cursor return `Ok(None)`; closing or dropping an unfinished broadcaster returns `Error::IncompleteRecording`. Segment cursors report `Error::IncompleteRecording`, `Error::RecordingLagged`, or `Error::SegmentUnavailable { segment }` instead of completing or skipping lost media: mark the recording truncated on those or on `MediaFailed`. A fetch or transmux error leaves the cursor in place, so call `next()` again to retry.

#### `import::Config::client` is removed ([#6374](https://github.com/moq-dev/moq/pull/6374))

The importer builds its own HTTP client, with a redirect policy that keeps every hop on the playlist's origin, so a caller can no longer supply a `reqwest::Client`. Drop the field. An origin that needs credentials or custom headers is not supported; front it with a proxy on the same origin.

#### `moq_hls::axum` is removed ([#8247](https://github.com/moq-dev/moq/pull/8247))

Depend on `axum` directly, at the version moq-hls uses, to name the `Router` that `Server::router` returns.

### Auto-trait changes

- `import::Import` lost `Sync`: it holds `moq_mux::container::fmp4::Import`, which lost `Sync` itself. [#10183](https://github.com/moq-dev/moq/pull/10183) restored both; no note ships.

### Disposition

- Covered by `## Unreleased` (as corrected above): #9930, #9720, #9041, #8088, #8030, #7943, #7607, #7836, #7652, #7571, #7324, #6783, #6777, #6694, #6517, #6649, #6624, #6495, #6426, #6250, #6253, #6153, #6009, #4978, (no PR: "fix(hls)!: report absolute segment disco..."), #4068
- Covered by the Missing notes above: #8247, #6374, #6600
- No note needed:
  - internal, or moq-net, moq-mux, and hang types those guides cover: #9967, #9923, #9848, #9875, #9719, #9794, #9807, #9770, #9714, #9553, #9633, #9490, #9409, #9281, #9264, #9251, #9130, #9054, #8938, #8910, #8977, #8962, #8961, #8638, #8395, #8220, #8276, #8292, #8298, #8266, #8268, #8122, #7806, #7678, #7729, #7752, #7597, #7628, #7489, #7218, #7027, #7172, #6937, #6843, #6752, #6751, #6464, #6496, #6465, #6529, #6449, #6636, #6298, #6482, #6054, #5678, #5967, #5930, #5681, #5562, #5560, #5083, #5252, #5082, #4904, #4915, #4982, #4741, #4032
  - never on release (`UnsupportedCpu`): #8432, #7984
  - manifest, docs, or build files only: #8852, #7873, #5664
  - `next_size` never released; `peek` is additive: #8335
  - tests or benches only: #8023, #6470, #5548
  - archive and history modules never released: #6262, #6171, #6138, #5725, #5732, #5715, #5720, #4034
  - range-addressed playlists were removed again (#6517): #5705

## rs/moq-rtmp (moq-rtmp 0.3.25 -> 0.22)

### Corrections to `## Unreleased`

- "Shared unsupported CPU error": drop. rind 0.4 ([#8432](https://github.com/moq-dev/moq/pull/8432)) deleted `UnsupportedCpu`; HEAD's `Error` has no such variant.
- "Handshake cryptography uses rind": the CPU checks are gone ([#8432](https://github.com/moq-dev/moq/pull/8432)), the `tls` feature is gone ([#8851](https://github.com/moq-dev/moq/pull/8851)), and `default_provider()` is infallible. Replace with:
  > RTMP handshake HMAC-SHA256 uses rind. The `tls` Cargo feature is removed: RTMPS is always built, and `default-features = false` no longer drops it. moq-rtmp no longer turns on rustls' aws-lc-rs provider, so build the TLS configs you pass with an explicit provider, such as `rind_rustls::default_provider()` or `moq_tokio::tls::Listen::server_config`. RTMP and RTMPS wire formats are unchanged.
- "`with_max_age(None)` is unlimited", "One builder vocabulary", "A clean end lingers", and "Export staleness is `max_delay`": every builder they name was replaced by option structs ([#9930](https://github.com/moq-dev/moq/pull/9930), [#8299](https://github.com/moq-dev/moq/pull/8299), [#8744](https://github.com/moq-dev/moq/pull/8744)). Replace all four with:
  > ### Requests and the client take option structs ([#8299](https://github.com/moq-dev/moq/pull/8299), [#8744](https://github.com/moq-dev/moq/pull/8744), [#9930](https://github.com/moq-dev/moq/pull/9930))
  >
  > | Before | After |
  > | --- | --- |
  > | `publish.with_max_age(..).with_bandwidth(..).accept(&origin, path)` | `publish.accept(Import::new(&origin, path))`, setting `import.ingest.{max_age, bandwidth, linger}` |
  > | `play.with_max_age(d).accept(&origin, path)` | `play.accept(Export::new(&origin, path))`, setting `export.delay = d` |
  > | `Client::connect(addr, app)` | `Client::connect(Connect::new("rtmp://host:1935/app".parse()?))`; `rtmps://` with `Connect::with_tls` |
  > | `Client::with_stream(stream, app)` | `Client::with_stream(stream, &url)` |
  > | `client.with_import_max_age(..).with_import_bandwidth(..).pull(key, &origin, path)` | `client.pull(Pull::new(key, &origin, path))`, setting `pull.ingest` |
  > | `client.with_export_max_age(d).publish(key, origin, path)` | `client.publish(Push::new(key, source))`, setting `push.delay = d`, with `source` a resolved `moq_mux::Source` |
  > | `DEFAULT_MAX_AGE`, `PUBLISH_IDLE_TIMEOUT` | removed |
  >
  > `Ingest::max_age` defaults to `hang::container::MAX_AGE` (30 s); `None` sets no publisher limit. The FLV release delay defaults to 500 ms instead of 2 s, and each frame is released that long after its decode time instead of dropping frames older than it. An ingest that ends cleanly (an unpublish, or a remote's `NetStream.Play.Complete` or `NetStream.Play.Stop`) keeps its finished broadcast up for `Ingest::linger` (default 30 s) before `Publish::accept` or `Client::pull` resolves; drop the future to close it early. `Client::publish` sends `deleteStream` when its broadcast finishes.
- "`run` and `Config` are removed": TLS moved again ([#9930](https://github.com/moq-dev/moq/pull/9930)). Replace the third sentence with:
  > Set TLS with `Server::with_tls(Tls::Off | Tls::Optional(config) | Tls::Required(config))` instead of `Config::tls` and `Config::plaintext`; `Server::with_plaintext` is gone.

### Missing notes

#### Server accepts and handshakes ([#9930](https://github.com/moq-dev/moq/pull/9930), [#8744](https://github.com/moq-dev/moq/pull/8744), [#8247](https://github.com/moq-dev/moq/pull/8247))

- `Server::accept` returns `Request<Conn>` instead of `Option<Request<Conn>>`; it never ends. Drop the `Some(..)` match.
- `accept_stream(stream, peer)` is `Request::handshake(stream, peer)`.
- `Conn` is an opaque stream instead of an enum with `Plain` and `Tls` variants; use it through `AsyncRead`/`AsyncWrite`.
- `Client` defaults to `Client<Conn>` instead of `Client<TcpStream>`.
- `moq_rtmp::rustls` is removed: depend on `rustls` directly to build the `ServerConfig` and `ClientConfig`.

### Auto-trait changes

None.

### Disposition

- Covered by `## Unreleased` (as corrected above): #9930, #8956, #8949, #8851, #8744, #8299, #8247, #7873, #7729, #6843, #6636, #6253, #5309, #4987, #4917
- No note needed:
  - never on release (`UnsupportedCpu`, CPU checks): #8432, #7984
  - internal, or moq-net and moq-mux types those guides cover: #9875, #9777, #9720, #9316, #9130, #8910, #8395, #8220, #8369, #8298, #8088, #8122, #7806, #7942, #7678, #7489, #7027, #7156, #7192, #7172, #6751, #6464, #6656, #6649, #5987, #5252, #5087, #4904, #4242
  - manifest, docs, or build files only: #9770, #8852, #7607, #6132, #4032
  - fuzz harness, off by default: #8707, #8392

## rs/moq-srt (moq-srt 0.3.25 -> 0.22)

### Corrections to `## Unreleased`

- "`with_max_age(None)` is unlimited", "`with_linger` keeps an ingest up; `with_follow` follows an egress", "One builder vocabulary", and "A finished ingest lingers": release had no `with_linger`, `with_follow`, or `with_max_delay`, and [#9930](https://github.com/moq-dev/moq/pull/9930) replaced every builder with option structs. Replace all four with:
  > ### Requests and the client take option structs ([#8268](https://github.com/moq-dev/moq/pull/8268), [#8299](https://github.com/moq-dev/moq/pull/8299), [#8949](https://github.com/moq-dev/moq/pull/8949), [#9930](https://github.com/moq-dev/moq/pull/9930))
  >
  > | Before | After |
  > | --- | --- |
  > | `Server::bind(addr, latency)` | `Server::bind(addr, config)`, with `config.latency` set on `Config::default()` (500 ms) |
  > | `Request::Subscribe(Subscribe)` | `Request::Play(Play)` |
  > | `publish.with_max_age(..).with_bandwidth(..).with_program(..).accept(&origin, path)` | `publish.accept(Import::new(&origin, path))`, setting `import.ingest.{max_age, bandwidth, linger}` and `import.program` |
  > | `subscribe.accept(&origin, path)` | `play.accept(Export::new(&origin, path))` |
  > | `Client::new(addr, resource).with_latency(l)` | `Client::new(addr, resource, config)?`, which refuses a resource containing `,` or `=` |
  > | `client.with_max_age(..).with_bandwidth(..).with_program(..).pull(&origin, path)` | `client.pull(Import::new(&origin, path))` |
  > | `client.publish(&origin, path)` | `client.publish(Export::new(&origin, path))` |
  > | `moq_srt::dial::Client` | `moq_srt::Client` |
  > | `Client::addr`, `Client::resource` fields | private |
  >
  > `Ingest::max_age` defaults to `hang::container::MAX_AGE` (30 s); `None` sets no publisher limit. An ingest whose stream ends cleanly keeps its finished broadcast up for `Ingest::linger` (default 30 s) before `Publish::accept` or `Client::pull` resolves; drop the future to close it early. A socket or demux error still closes it at once. An egress ends when its publisher does unless `Export::follow` waits for the same identity, or `Export::stitch` follows a replacement as a program switch.
- "`run` and `Config` are removed": the replacements it names are gone too. Replace the third sentence with:
  > `Config::latency` is `moq_srt::Config::latency`, passed to `Server::bind`; `Config::max_age` and `Config::program` are `Import::ingest.max_age` and `Import::program`.

### Missing notes

None beyond the corrections.

### Auto-trait changes

None.

### Disposition

- Covered by `## Unreleased` (as corrected above): #9930, #8949, #8299, #8268, #7729, #6843, #6656, #6636, #6253, #5553, #5147
- No note needed:
  - internal, or moq-net and moq-mux types those guides cover: #9923, #9875, #9794, #9720, #9385, #9281, #8939, #8907, #8395, #8220, #8088, #8122, #7981, #7806, #7678, #7489, #7027, #7172, #6751, #6464, #5795, #5681, #5561, #5311, #5288, #5252, #5087, #4645, #4904, #4909, #4032, #4242
  - manifest, docs, or build files only: #7607

## rs/moq-rtsp (moq-rtsp, unpublished -> 0.22)

Not on crates.io or `origin/release`, and it has no `MIGRATE.md`; its first release needs no migration.

### Disposition

- No note needed:
  - moq-rtsp was never published: #9923, #9930, #9875, #9770, #9714, #9720, #9633, #9490, #9409, #9150, #8946, #8638, #8220, #7806, #7597, #7489, #7027, #6464
  - manifest, docs, or build files only: #7607

## rs/moq-webrtc (moq-rtc 0.3.27 -> moq-webrtc 0.22)

`moq-rtc` 0.3.27 is published (`origin/release:rs/moq-rtc`); `moq-webrtc` is its rename ([#8122](https://github.com/moq-dev/moq/pull/8122)). The guide must migrate moq-rtc users, so its title and transition section name both crates. The entries below are diffed against `origin/release:rs/moq-rtc/src`.

### Corrections to `## Unreleased`

- The file is titled "Migrating moq-rtc" but lives in `rs/moq-webrtc`. Retitle it `# Migrating moq-webrtc` and open the transition section with:
  > ### `moq-rtc` is `moq-webrtc` ([#8122](https://github.com/moq-dev/moq/pull/8122))
  >
  > Depend on `moq-webrtc` instead of `moq-rtc`, and rename `moq_rtc::` paths to `moq_webrtc::`.
- "`Config::max_age` of `None` is unlimited ([#7729](https://github.com/moq-dev/moq/pull/7729))": `server::Config::max_age` and `client::Config::max_age` are gone ([#8299](https://github.com/moq-dev/moq/pull/8299)). Replace with:
  > ### Ingest options move to `moq_mux::Ingest` ([#8299](https://github.com/moq-dev/moq/pull/8299), [#7729](https://github.com/moq-dev/moq/pull/7729))
  >
  > `server::Config::{max_age, bandwidth, udp_bind}` and `client::Config::{max_age, bandwidth, ice_candidates}` are removed. Pass a `moq_mux::Ingest` instead: `Server::publish_router(publisher, ingest, rate)`, or `whip::Request::ingest` for `whip::accept`. `Ingest::max_age` defaults to `hang::container::MAX_AGE` (30 s); `None` sets no publisher limit. A WHIP publisher is capped by the router's `rate` or `whip::Request::rate`, steering it with TIAS and REMB and closing a session past the cap plus its burst.
- "`moq_net::Path` has no lifetime": `accept` takes a request struct now ([#8299](https://github.com/moq-dev/moq/pull/8299)). Replace with:
  > `server::whip::accept(&server, &publisher, path, offer)` is `whip::accept(&server, whip::Request::new(&publisher, path, offer))`, and `whep::accept(&server, &subscriber, path, offer)` is `whep::accept(&server, whep::Request::new(&subscriber, path, offer))`. The path is an `impl Into<moq_net::Path>`: pass a `Path`, from `moq_net::Path::new(s)?` or `moq_net::Path::from_static`. See moq-net's migration for the rest.
- "Client calls run the session": `Client::subscribe` is `Client::pull` ([#8949](https://github.com/moq-dev/moq/pull/8949), [#8997](https://github.com/moq-dev/moq/pull/8997)) and `publish` takes a source ([#7192](https://github.com/moq-dev/moq/pull/7192)). Replace the first sentence with:
  > `Client::publish(url, source)` and `Client::pull(url, &broadcast, &catalog)` resolve once the session ends, instead of once it negotiates. `publish` takes a resolved `moq_mux::Source` instead of an origin and path, and `pull` (formerly `subscribe(url, broadcast)`) takes the broadcast and the `moq_mux::catalog::Producer` its renditions are published on; it aborts both with the cause when the session ends.
- "One router path": `publish_router` also takes the ingest ([#8299](https://github.com/moq-dev/moq/pull/8299)) and the WHIP rate cap. Replace the second sentence with:
  > Call `server.publish_router(publisher, ingest, rate)` (`rate` is `None` for uncapped) and `server.subscribe_router(subscriber)` instead.
- "A WHIP `DELETE` lingers": `server::Config::linger` never existed on release and is gone. Replace `server::Config::linger` with `the ingest's moq_mux::Ingest::linger`.
- "Sessions return their UDP wire source (#5632)": drop. [#6454](https://github.com/moq-dev/moq/pull/6454) removed `wire::Source`; `Client::publish` returns `Result<()>` as on release.

### Missing notes

#### The server binds its UDP socket at startup ([#8935](https://github.com/moq-dev/moq/pull/8935))

`Server::new(config)` is `Server::bind(addr, config).await?`: pass the address you set as `udp_bind` (release defaulted to `0.0.0.0:0`). `Server::local_addr()` reports the bound one. `server::Config::ice_candidates` are advertised with their own ports: write the public port you forward to the bound one, or port 0 to keep the bound port.

#### `Client::new` is fallible ([#8229](https://github.com/moq-dev/moq/pull/8229))

`Client::new(config)` is `Client::new()`, which returns `Result<Client>`; add `?`. `client::Config` is removed ([#10687](https://github.com/moq-dev/moq/pull/10687)).

#### Errors and re-exports ([#8268](https://github.com/moq-dev/moq/pull/8268), [#9930](https://github.com/moq-dev/moq/pull/9930), [#8247](https://github.com/moq-dev/moq/pull/8247))

- `Error::SessionNotFound` and `Error::SessionClosed` are removed.
- `Error` is `Clone`, so `Error::Io` holds an `Arc<std::io::Error>`; `From<std::io::Error>` still converts.
- `moq_rtc::axum` and `moq_rtc::url` are removed: depend on `axum` and `url` directly.

### Auto-trait changes

None.

### Disposition

- Covered by `## Unreleased` (as corrected above): #8997, #8949, #8299, #8122, #7729, #7373, #7192, #6843, #6649, #6636, #6454, #6253
- Covered by the Missing notes above: #9930, #8935, #8247, #8268, #8229
- No note needed:
  - internal, or moq-net and moq-mux types those guides cover: #9979, #9923, #8432, #9875, #9794, #9807, #9714, #9720, #9633, #9490, #9409, #9362, #9316, #9281, #9150, #9151, #9054, #8946, #8638, #8375, #8220, #8276, #8292, #8088, #7806, #7678, #7736, #7652, #7489, #7027, #6994, #7037, #7172, #6937, #6783, #6648, #6752, #6751, #6464, #6656, #6529, #6298, #5678, #5930, #5311, #5288, #5252, #5087, #4904, #4915, #4916, #4034, #4384, #4032, #4242
  - manifest, docs, or build files only: #8852, #7607, #6132
  - never on release (peer-to-peer, `wire::Source`, ICE vendoring): #8771, #8392, #8266, #5632
  - tests or benches only: #5083

## Decisions

Decided 2026-12-01 (maintainer, /quest-run); the [delta pass](/quest/m3/release/migrate-audit.md) records each.

- The moq-relay `Sync` losses (`Cache`, `cluster::Options`, `auth::Lease`) and `Auth`'s unwind-safety loss are documented, not restored, with the note above. Rejected: folding them into restore-sync.
- moq-hls `import::Import` follows moq-mux: [#10183](https://github.com/moq-dev/moq/pull/10183) restored its `Sync`.

## Notes for the cut

- The brief's m2 PRs ([#9919](https://github.com/moq-dev/moq/pull/9919), [#9920](https://github.com/moq-dev/moq/pull/9920), [#9923](https://github.com/moq-dev/moq/pull/9923), [#9924](https://github.com/moq-dev/moq/pull/9924), [#9930](https://github.com/moq-dev/moq/pull/9930), [#9931](https://github.com/moq-dev/moq/pull/9931), [#9970](https://github.com/moq-dev/moq/pull/9970)) are all merged on HEAD 18ec1af051, so this audit includes them rather than skipping them.
- `moq-rtc` 0.3.27 is published (`origin/release:rs/moq-rtc`), so `rs/moq-webrtc/MIGRATE.md` must carry a real `moq-rtc 0.3 -> moq-webrtc 0.22` transition, not "first release".
- moq-rtsp is unpublished; every break touching it is dispositioned "never published".
- Grant JSON contract changes ([#8933](https://github.com/moq-dev/moq/pull/8933), [#8923](https://github.com/moq-dev/moq/pull/8923), [#9001](https://github.com/moq-dev/moq/pull/9001)) belong in moq-auth's guide; the relay and CLI sections only cover their flags and the `link`/`peer` marking a relay needs.
- The QUIC stack crate is `kuic` since [#9996](https://github.com/moq-dev/moq/pull/9996); no relay or CLI entry names `moq-quic`, so nothing here changes.
- [#8997](https://github.com/moq-dev/moq/pull/8997) (non-`!`) changed `moq_webrtc::Client::pull`'s signature; `pull` itself is new since release, so its net change is folded into the "Client calls run the session" correction.
- [#8335](https://github.com/moq-dev/moq/pull/8335) (non-`!`) replaced `segments::Consumer::next_size` with `peek`; `next_size` was never released, so no note.
- [#8478](https://github.com/moq-dev/moq/pull/8478) (first dial fails fast) is not in this group's input for moq-cli but changes `moq --connect` at startup; the moq-cli note above cites it, and it is dispositioned under moq-gst. moq-tokio's guide should carry the library side.
- The `async` methods several hls entries name (`Broadcaster::ready`, `Rendition::playable`, `segments::Consumer::next`) are generated from their `poll_*` forms by `#[kio::wrapper]` under the default `async` feature, so they still exist.
