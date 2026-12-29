# Migrating moq-tokio

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Disabled WebSocket fallback cannot carry a delay

`connect.websocket.enabled = false` combined with an explicit
`connect.websocket.delay` now fails during client initialization. Remove the
delay when disabling WebSocket, or leave WebSocket enabled.

### QUIC-LB and preferred addresses are `listen::Routing` ([#14741](https://github.com/moq-dev/moq/pull/14741))

`listen::Config` and `listen::Resolved` no longer carry `lb`, `preferred_v4`, or `preferred_v6`, so a binary flattening `listen::Config` no longer takes `--listen-lb-*` or `--listen-preferred-*`.
Only servers sharing one address need them. Flatten `listen::Routing` beside it to keep them, and pass both:

```rust
let mut server = moq_tokio::server::Config::default();
server.listen = listen;
server.routing = routing;
let server = server.init()?;
```

### Watch connection changes and sample one session ([#14761](https://github.com/moq-dev/moq/pull/14761))

Replace `Monitor::state_changed(after)` and `Observation::revision` with a cursor from
`monitor.watch()`. For lifecycle changes alone, replace `Monitor::lifecycle_changed(after)`
and `Observation::lifecycle_revision` with `monitor.lifecycle()`. Each cursor starts at the
current state. Reading it or receiving a change advances only that cursor.

```rust
let mut watch = connection.monitor().lifecycle();
let mut state = watch.current();
while !matches!(state.phase, moq_tokio::connection::Phase::Closed { .. }) {
    state = watch.changed().await?;
}
```

Poll-based code can call `watch.poll_changed(waiter)`. Keep `monitor.state()` for a
one-off observation. `Client::connect` still returns `Connecting`.

Replace the six session-specific calls on `Connection` with one `connection.live()`.
Handle `None` once when offline. With `Some(live)`, read `live.version`, `live.transport`,
`live.observed_address`, `live.peer_identity`, and `live.draining` in place of the methods
of the same names. The address and identity remain optional. Use `live.consume_broadcast(path)?`
for a direct read and `live.stats` for statistics from that same session. Take a new snapshot
after a handover or reconnect. Holding a snapshot leaves the session free to close.

### `Log::init` returns the level handle ([#14723](https://github.com/moq-dev/moq/pull/14723))

`Log::init` returns `Result<LogHandle>` instead of `Result<()>`, and `Log::init_handle` is removed:

```rust
// 0.22
let handle = log.init_handle()?;
// 0.23
let handle = log.init()?;
```

If you only start logging, keep `log.init()?;`: dropping the handle leaves the level as it is.
Where the `()` was the value, such as a closure or match arm returning `log.init()`, add `.map(drop)`.

To log through a `tracing_subscriber::Layer` of your own, or from a plugin that must leave the
`log` crate's logger to its host, install `Log::subscriber(layer)` yourself. `Log::output()` is the
layer `init` logs through. They replace the private `_plugin` feature and its `Log::init_tracing`,
which are removed:

```rust
let (subscriber, handle) = log.subscriber(log.output()?)?;
tracing::subscriber::set_global_default(subscriber)?;
```

### `mdns` and `http-cert` are opt-in for no-default builds ([#14774](https://github.com/moq-dev/moq/pull/14774))

The `mdns-sd` and `reqwest` dependencies are now behind the `mdns` and `http-cert` features.
Both remain enabled by default. A dependency using `default-features = false` must enable
`mdns` to use `moq_tokio::mdns` and `http-cert` to use `http://` certificate fingerprint
bootstrap:

```toml
moq-tokio = { version = "0.23", default-features = false, features = ["http-cert", "mdns"] }
```

Without `http-cert`, an `http://` fingerprint bootstrap fails with `Error::FetchFingerprint`.
`mdns::Error` no longer implements `From<mdns_sd::Error>`, so callers that combine the two
error types must map the `mdns-sd` error explicitly at their boundary.

## 0.19 -> 0.22

0.19.38 ran QUIC on noq and kept its QUIC stack private. `quic::driver` and `quic::web` are
public only with the `test-support` feature, which can change in any release, so nothing
below covers them.

### Cargo features are gone ([#8852](https://github.com/moq-dev/moq/pull/8852), [#8853](https://github.com/moq-dev/moq/pull/8853))

Every transport, mDNS, and qlog always compile. Delete `noq`, `websocket`, `tcp`, `uds`, `mdns`,
`qlog`, `_transport`, and `_certs` from `features = [...]`; Cargo errors on an unknown
feature. `qlog_supported()` and `Error::QlogUnsupported` are removed, since capture is always
available. The default features are now `env-filter`, `toml`, and `watch`.

### QUIC runs on kuic ([#5664](https://github.com/moq-dev/moq/pull/5664))

The QUIC stack is MoQ's own kuic instead of noq. `Error::Noq` is `Error::Quic`, carrying a
`moq_tokio::quic::Error`, and the `noq` module is removed. A qlog directory gets one file per
endpoint instead of one per connection.

### Transport cryptography uses rind

Remove the `aws-lc-rs` and `ring` Cargo features. Self-signed certificates and mDNS and
QUIC-LB authentication use rind. Wire formats are unchanged.

`crypto` re-exports moq-crypto's `Provider`, `provider`, and `install_default`:

- `crypto::provider()` returns rustls' process default, first installing rind's when none
  is installed, instead of falling back to aws-lc-rs or ring. To run on another provider,
  install it with `CryptoProvider::install_default` before anything calls this.
- `crypto::install_default()` returns `()` instead of `Result<(), Provider>`, and keeps a
  provider the process already installed. Replace `let _ = crypto::install_default();`
  with `crypto::install_default();`.
- `tls::Error::NoCryptoProvider` is removed.
- A failure to draw a self-signed certificate's random serial is `tls::Error::Rcgen`.

### `settings` and the whole-crate re-exports are removed ([#8747](https://github.com/moq-dev/moq/pull/8747), [#8247](https://github.com/moq-dev/moq/pull/8247))

- `moq_tokio::settings` (`Listen`, `Connect`, `Quic`, `Log`, `Iroh`) is removed. A binary that
  flattened them into a `#[derive(usage_rs::Config)]` registry uses the `SETTINGS_REGISTRY` its
  `#[derive(usage_rs::Cli)]` root generates.
- `moq_tokio::{moq_net, rustls, notify, jni}` are removed. Depend on `moq-net`, `rustls`,
  `notify`, and `jni` (Android) directly.
- `watch::Files::new` returns `moq_tokio::Result<Files>`, failing with the new `Error::Watch`.

### `Client::connect` returns `Connecting`, and `Status` is gone ([#9979](https://github.com/moq-dev/moq/pull/9979), [#9150](https://github.com/moq-dev/moq/pull/9150), [#8370](https://github.com/moq-dev/moq/pull/8370), [#8954](https://github.com/moq-dev/moq/pull/8954), [#10685](https://github.com/moq-dev/moq/pull/10685))

`Client::connect` returns a `Connecting` that resolves to the `Connection` once the first
session is established. `Client::publish` and `consume` are removed: call
`client.with_publisher(origin).connect(url)` or `client.with_subscriber(origin).connect(url)`.
`Connection::established()` and `poll_established()` are removed. Take a monitor or a
persistent handle (`allocator()`, `tokens()`, ...) from the `Connecting` before awaiting it,
and call `Connecting::abort` to stop the dial.

```rust
// 0.19
let connection = client.connect(url).established().await?;
// 0.22
let connection = client.connect(url).await?;
```

`Status`, `Connection::status()`, and `poll_status()` are removed. Watch
`connection.monitor().state_changed(revision)` and match `connection::Phase`, whose variants
carry their data (`Phase::Connected { transport, version, .. }`, `Phase::Disconnected { failure, .. }`).
`Phase`, its variants, and `connection::Observation` are `#[non_exhaustive]`, so a match also
needs a `_` arm and a destructure needs `..`.

`Restart` is `moq_net::reconnect::Restart`, re-exported: `Restart::Wait` is removed, so use
`Restart::Handoff` or `Redial`. `connection::Goaway` is `connection::Handover`, the type of
`connect::Config::goaway`.

### Clients and servers name peers by node, and drop the origin shortcuts ([#8959](https://github.com/moq-dev/moq/pull/8959), [#8266](https://github.com/moq-dev/moq/pull/8266), [#8461](https://github.com/moq-dev/moq/pull/8461), [#9477](https://github.com/moq-dev/moq/pull/9477), [#10685](https://github.com/moq-dev/moq/pull/10685))

- `Client::with_peer_hop(hop)` and `server::Request::with_peer_hop(hop)` are
  `with_peer_node(node)`, taking a `moq_net::NodeId`; `Request::peer_hop()` is
  `declared_node()`, returning `Option<moq_net::NodeId>`. The id the connection assigns
  the peer is `Connection::peer_node()`.
- `Client::with_origin(origin)` is removed: call
  `client.with_publisher(&origin).with_subscriber(origin)`.
- `Server::serve_publish(origin)`, `serve_consume(origin)`, and `serve_both(publish, subscribe)`
  are removed. Set `server::Config::publisher` and `subscriber` (or call `with_publisher`
  and `with_subscriber` on each request), then run the accept loop yourself: for each
  `listener.accept().await?`, call `ok().await` and hold the returned `Session` until
  `closed()` resolves, in its own task: dropping the last handle closes the session.

### The dial target is `connect::Target` ([#10685](https://github.com/moq-dev/moq/pull/10685))

`connect::Config::url` moved to `connect::Target::url`, beside the new `tokens`
(`--connect-token`); the `--connect` flag, `MOQ_CONNECT`, and the `connect.url` key are
unchanged. A binary that dials one peer flattens `connect::Peer { target, config }` in place of
`connect::Config` and reads `peer.target.url`. `Peer::init(quic)` builds a client that presents
the target's tokens; pass `target.url` to `Client::connect`.

### "Epoch" means only the publisher epoch ([#5146](https://github.com/moq-dev/moq/pull/5146))

The reconnect counter is `connects()`; rename `epoch()` calls.

### `Redirect::resolve` is removed ([#4854](https://github.com/moq-dev/moq/pull/4854))

`Redirect` stays, and `connection::Goaway` is `connection::Handover` (see above), but the lenient `resolve(uri, current)` is gone.
Follow a GOAWAY through the connection, which validates the target itself: set `config.goaway.redirect`.

### Accepting and refusing requests ([#7360](https://github.com/moq-dev/moq/pull/7360), [#6612](https://github.com/moq-dev/moq/pull/6612), [#9931](https://github.com/moq-dev/moq/pull/9931), [#9150](https://github.com/moq-dev/moq/pull/9150))

- `Listener::accept` returns `Result<Request>` instead of `Option<Request>`, and fails on a
  dead transport with the new `Error::Accept`. Replace `while let Some(r) = l.accept().await`
  with `loop { let r = l.accept().await?; ... }`.
- `server::Reject` is removed, and `Request::reject` takes a `moq_net::SessionError` and
  returns `()`: replace `request.reject(Reject::Unauthorized).await?` with
  `request.reject(SessionError::Unauthorized)`, and `Reject::App(code)` with
  `SessionError::App(code)`.
- `Server::local_addr` and `Listener::local_addr` return `Option<SocketAddr>`; `None` replaces
  `Err(NoBackend)`.

### The listeners are reached only through `Server` ([#9931](https://github.com/moq-dev/moq/pull/9931), [#6960](https://github.com/moq-dev/moq/pull/6960), [#8912](https://github.com/moq-dev/moq/pull/8912))

`tcp::Listener`, `unix::Listener`, and `unix::PeerCred` are no longer public, and
`websocket::Listener::accept` is removed. Configure them through `server::Config` (`listen.tcp`,
`listen.unix` and its allowlist, `websocket`) and accept `server::Request`s from the
`Listener`. To serve WebSocket upgrades from your own HTTP server, call
`websocket::accept(io, options)`, which returns `(websocket::Setup, websocket::Driver)`; spawn
the driver.

### A WebSocket client must offer a QMux subprotocol ([#6231](https://github.com/moq-dev/moq/pull/6231))

`websocket::accept` and the WebSocket listener refuse an upgrade without a QMux
subprotocol; the legacy `webtransport` format is gone.

### Settings no listener reads stop startup ([#5006](https://github.com/moq-dev/moq/pull/5006))

A stream-only listener (TCP or Unix, no QUIC bind) refuses the QUIC-only `preferred_v4` / `preferred_v6` and `lb.id`, and a TLS cert, key, or `generate` unless `tcp.tls` serves it.
`unix.allow_*` needs `unix.bind`.
Each used to be ignored: drop it, or add the listener it configures.

### A client CA needs a QUIC or `tls://` listener

A stream-only listener with `listen.tls.root` returns `Error::MtlsUnsupported` unless `tcp.tls` verifies it, instead of silently verifying nothing.

### Pinned TLS peers are removed ([#8957](https://github.com/moq-dev/moq/pull/8957))

`tls::Peers`, `tls::Listen::peers`, and `tls::Error::PeersWithRoots` are removed. Pin client
certificates with a CA in `listen.tls.root` and let the auth server grant them.

### A listener builds its peers' identities

`tls::PeerIdentity::from_chain` is removed. A listener outside this crate that ran its own mTLS handshake, such as the `moq-uring` workers, calls `tls::Serve::peer(chain)` on the `Serve` its TLS config came from.
The identity then carries the roots that listener trusts, so `PeerIdentity::lineage` ends at the root the chain verified against even when the client did not send it.

### Rotating TLS identities are a `tls::Serve` ([#5312](https://github.com/moq-dev/moq/pull/5312))

`tls::Listen::server_config_reloading` and `tls::ReloadingServerConfig` are gone; load once with `tls::Listen::load` and read each handshake's config from the returned `tls::Serve` with `config(alpns)`.
`Error::WorkerTlsGenerate` is gone because generated certificates now work on workers too.
A TLS trust-root watcher that fails to register now fails client and server construction.

### The dial-side client certificate reloads from disk

With the `watch` feature, `tls::Connect`'s `cert` and `key` files are watched like its roots: a rewritten pair is presented on the next handshake, and the last valid pair is kept while the files are missing, malformed, or mismatched.
Session resumption is then disabled for a config with a client certificate from disk, so a new certificate takes effect on every subsequent handshake.
`tls::Error::ClientAuth` is removed: a key that doesn't match its certificate is `tls::Error::KeyMismatch`, as on the listen side, and a key the crypto provider can't load is the new `tls::Error::LoadKey` on both sides.

### `Transport` names WebTransport and TLS

`server::Transport` is `moq_tokio::Transport`, with no re-export.
A WebTransport session reports `Transport::WebTransport` (`"webtransport"` in logs); `Quic` now means raw QUIC only, so match both where you meant either.
A `tls://` session reports `Transport::Tls` (`"tls"`) instead of `Tcp`.
`Connection::transport()` reports the live transport.

### QUIC settings: `ping_interval`, and congestion control by algorithm ([#9876](https://github.com/moq-dev/moq/pull/9876), [#8944](https://github.com/moq-dev/moq/pull/8944), [#6529](https://github.com/moq-dev/moq/pull/6529), [#10744](https://github.com/moq-dev/moq/pull/10744))

- `quic::Config::keep_alive` and `quic::Resolved::keep_alive` are `ping_interval`
  (`--quic-ping-interval`, `MOQ_QUIC_PING_INTERVAL`, `quic.ping_interval`). The old names still
  parse but fail startup naming the replacement.
- `CongestionControl::Loss` is `Cubic` and `Delay` is `Bbr`, now the default; `Unlimited` is
  new. Config and flags take `bbr`, `cubic`, or `unlimited`, and `loss` and `delay` fail at
  startup.
- `CongestionControl` gains `Custom(Arc<dyn kongest::Factory + Send + Sync>)`, an
  application's own controller, and is no longer `Copy`: clone where you copied, as in
  `config.congestion_control.clone().unwrap_or_default()`, or match by reference. `Custom` has
  no text form, so serializing a config that holds it fails.
- `connect::Config::quic` and `listen::Config::quic` are removed: set `client::Config::quic`
  or `server::Config::quic`. `connect::Config::once` is removed: call
  `Client::with_reconnect(false)`.

### Config durations are optional

Wrap durations in `Some(...)` for connect `race` and `resolution_delay`; QUIC
`ping_interval`; backoff `initial`; GOAWAY `handover`; and WebSocket `delay`, as a
`cli::Duration` (`Some(d.into())`). Connect `timeout`, listen `timeout`, QUIC
`idle_timeout`, and backoff `max` and `timeout` are `Option<cli::Bound>`: write `none`
(flags, env, TOML) or `Some(cli::Bound::NONE)` (code) where you used `0s` to turn one off.
`None` uses the default. A zero fails with `Error::ZeroBound`, `Error::IdleTimeoutRange`, or
`Error::PingIntervalZero`.

A value set in code now wins over the parser default unless the flag or environment
variable was actually given. An unset backoff `timeout` retries forever instead of for 10
seconds ([#8265](https://github.com/moq-dev/moq/pull/8265)). TOML keys are unchanged.

### QMux sessions take `quic.idle_timeout` and `quic.ping_interval` ([#10130](https://github.com/moq-dev/moq/pull/10130))

A set `quic.idle_timeout` (`--quic-idle-timeout`) now also closes a quiet WebSocket, `tcp://`,
`tls://`, or `unix://` session, and `quic.ping_interval` sets how long its peer may go unheard
before a probe; unset, QMux keeps a 30 s idle timeout rather than QUIC's 10 s, since its probes
wait behind TCP's retransmit backoff. A WebSocket session no longer pings every 5 s: it probes
at 3/10 of the idle timeout (9 s at the default), with WebSocket Pings on `qmux-00` and QMux
`QX_PING` on drafts 01 and later. Set `quic.ping_interval` to probe more often. With
`quic.idle_timeout = none` on both ends and `quic.ping_interval` unset, a quiet QMux session sends nothing, its 1 s RTT probe
included, so it reports no RTT; behind a proxy with its own idle limit (Cloudflare's is about
100 s), expect the proxy to close it.

### Smaller default windows, with a floor, which qmux shares ([#7624](https://github.com/moq-dev/moq/pull/7624), [#5878](https://github.com/moq-dev/moq/pull/5878))

A QUIC connection defaults to a 4 MiB receive window, a 4 MiB stream receive window, and a
4 MiB send window, down from 64 MiB, 4 MiB, and 16 MiB; the defaults are public as
`quic::DEFAULT_RECEIVE_WINDOW`, `DEFAULT_STREAM_RECEIVE_WINDOW`, and `DEFAULT_SEND_WINDOW`.
A `quic.receive_window` below 1 MiB fails with `Error::ReceiveWindowTooSmall`. Set the
`[quic]` windows explicitly to keep the old behavior, such as for a path whose
bandwidth-delay product exceeds them.

Every qmux session (WebSocket, `tcp://`, `unix://`) starts at the `[quic]` windows and
stream count, and leases receive credit, so a stream can now fail as evicted. A `Server`
applies its `[quic]` to every qmux listener. `websocket::accept` reads it from
`websocket::Options::quic`; set it to your config's `quic.resolve()`.

### `quic::Resolved` windows are plain numbers ([#5871](https://github.com/moq-dev/moq/pull/5871))

`quic::Resolved`'s `receive_window`, `stream_receive_window`, and `send_window` are plain
`u64`s with the defaults filled in, and `quic.max_streams = 0` is refused.

### QUIC-LB settings are `[listen.lb]` ([#6529](https://github.com/moq-dev/moq/pull/6529), [#7539](https://github.com/moq-dev/moq/pull/7539), [#8924](https://github.com/moq-dev/moq/pull/8924), [#5114](https://github.com/moq-dev/moq/pull/5114), [#10685](https://github.com/moq-dev/moq/pull/10685))

`listen::Config::load_balancer: Option<quic::LoadBalancer>` is `listen::Config::lb:
listen::LoadBalancer { id: Option<ServerId>, nonce: Option<usize>, forward }`, and
`quic::LoadBalancer` is removed. `listen::LoadBalancer` is `#[non_exhaustive]`: start from
`Default::default()` and set its fields. TOML `listen.lb_id` and `listen.lb_nonce` are `[listen.lb]`
`id` and `nonce`, and `--listen-quic-lb-id` / `--listen-quic-lb-nonce`
(`MOQ_LISTEN_QUIC_LB_*`) are `--listen-lb-id` / `--listen-lb-nonce` (`MOQ_LISTEN_LB_*`); the
released flags stop startup naming the new one. The new `forward` (`[listen.lb.forward]`)
forwards QUIC packets to the server their connection ID names; it defaults off.

`[listen.lb] nonce` without `id` fails to start, so set `id` next to it.

### Key logging is opt-in ([#5907](https://github.com/moq-dev/moq/pull/5907))

`SSLKEYLOGFILE` alone no longer writes TLS session secrets.
Set `quic::Config::keylog` (`--quic-keylog`, `MOQ_QUIC_KEYLOG`, `[quic] keylog`) as well.
Setting it without `SSLKEYLOGFILE` fails with `Error::KeylogUnset`.

### `moq-lite-07-wip` is `moq-lite-07` ([#10595](https://github.com/moq-dev/moq/pull/10595))

`connect.version` (`--connect-version`) and `listen.version` take `moq-lite-07` in place of
`moq-lite-07-wip`, and lite-07 is now the default: servers accept it and clients prefer it. A
wip peer and a final peer refuse each other, so upgrade both ends together.

### The generic transport adapters are removed ([#7771](https://github.com/moq-dev/moq/pull/7771))

`transport::Session`, `transport::SendStream`, and `transport::RecvStream`, the wrappers
that ran any `web_transport_trait` session as MoQ, are removed with the `web_transport_trait`
dependency. Implement `moq_net::transport::poll` for a custom transport and pass it to
moq-net directly. `transport` now holds only `Transport`.

### The iroh backend is removed ([#7345](https://github.com/moq-dev/moq/pull/7345))

The `iroh` feature and module are gone, with `Client::with_iroh` and `with_iroh_addrs`,
`server::Config::iroh`, `Server::iroh_endpoint` and `Listener::iroh_endpoint`,
`Transport::Iroh`, and `Error::Iroh` and `Error::IrohDisabled`.
Connect over QUIC or WebTransport instead; an `iroh://` URL no longer dials.

### Workers are unpinned by default ([#5688](https://github.com/moq-dev/moq/pull/5688), [#10684](https://github.com/moq-dev/moq/pull/10684))

`worker::Config::new(count)` no longer pins worker *i* to core *i*.
Set the `pin` field to keep pinning; `worker::Config::auto()` sizes the group to the
process's cores. The count is a `NonZeroU16`, so zero no longer means one.

```rust
let mut workers = moq_tokio::worker::Config::new(std::num::NonZeroU16::new(8).unwrap());
workers.pin = true;
```

### `mdns::Secret` is `secret::Secret`, read from a file ([#5910](https://github.com/moq-dev/moq/pull/5910), [#9931](https://github.com/moq-dev/moq/pull/9931), [#10693](https://github.com/moq-dev/moq/pull/10693))

The 32-byte secret type moved out of `mdns` so `listen.reset.secret` shares it, and it no longer parses inline hex.
Name it `moq_tokio::secret::Secret`.
Replace `Secret::load(value)` with `Secret::read(path)`, which reads a file of 64 hexadecimal characters and returns `secret::Error`; replace `Secret::new(hex)` and `str::parse` with `Secret::from([u8; 32])`, decoding the hex yourself.

`mdns::ct_eq` is private, and `mdns::Discovery::verify_credential` is removed. Compare
credentials with `rind::constant_time::verify`:
`rind::constant_time::verify(discovery.credential().as_bytes(), presented.as_bytes()).is_ok()`.

### `jemalloc` exports an `Allocator` instead of tikv-jemallocator ([#6053](https://github.com/moq-dev/moq/pull/6053))

`jemalloc::tikv_jemallocator` is removed. Install `moq_tokio::jemalloc::Allocator` as the
`#[global_allocator]`, or depend on `tikv-jemallocator = "0.7"` yourself.

### Usage types come from usage-rs 7 ([#6060](https://github.com/moq-dev/moq/pull/6060))

The `Args` and `Config` derives now implement usage-rs 7 traits, and the `cli::usage` re-export is removed.
A CLI that flattens these types depends on `usage-rs = "7"` under its own name: the derives emit `::usage_rs` paths and no longer read `Cargo.toml`.
Rename a `usage = { package = "usage-rs" }` alias to `usage-rs`, or add `#[usage(crate = usage)]` to each derive.

### The `android-logcat` feature is removed ([#4608](https://github.com/moq-dev/moq/pull/4608))

Android builds always log to logcat.
Drop the feature from your dependency.

### `Connection` and `mdns::Discovery` are no longer unwind-safe

`Connection` and `mdns::Discovery` are no longer `UnwindSafe`; wrap them in `std::panic::AssertUnwindSafe` to move them into `catch_unwind`.

## moq-native 0.19 -> moq-tokio 0.19

### moq-native is moq-tokio (#2896)

moq-native 0.20.0 is a stub that fails to compile, pointing at the rename.
Names sit under their modules: `connection::Goaway`, `connection::Monitor`, `transport::Session` (#3745).

```rust
let client = moq_tokio::connect::Config::default().init(quic)?;
client.with_origin(origin);
```

### Origins

`Origin::random().produce()` is `moq_tokio::origin::spawn()`.
