# 0.22 migration ledger: runtimes, transports, auth, and stats

## rs/kio (kio 0.6.4 -> 0.7)

### Corrections to `## Unreleased`

- "`Wall::MOQ_EPOCH` removed and `MOQ_SIM_SEED` renamed ([kixel-ai/kio#22](https://github.com/kixel-ai/kio/pull/22))": drop. kio 0.6.4 had no `clock` module and no `sim` feature (no features at all), so `Wall`, `Wall::MOQ_EPOCH`, and `MOQ_SIM_SEED` never shipped in a release; `kio::clock` and `KIO_SIM_SEED` are additions.
- "`async` methods moved behind the `async` feature ([moq-dev/moq#7506](https://github.com/moq-dev/moq/pull/7506))": names `ConsumerWeak::closed` and `ProducerWeak::closed`, renamed by [#9931](https://github.com/moq-dev/moq/pull/9931) and [#9964](https://github.com/moq-dev/moq/pull/9964), and `clock::drive` and `clock::Interval::tick`, which 0.6.4 never had. Replace the first paragraph with:
  > `Queue::{push, pop}`, `Producer::{wait, closed, wanted_changed}`, `Consumer::{wait,
  > closed}`, `Shared::wait`, `ConsumerPassive::closed`, and `ProducerPassive::closed`
  > now compile only with the new `async` feature, which is off by default; `sim` enables
  > it. Add `features = ["async"]` to the `kio` dependency of each crate that `.await`s
  > them. Each `poll_*` method is unchanged, and still drives the same wait without it.
- "Used and unused renamed to wanted ([moq-dev/moq#7036](https://github.com/moq-dev/moq/pull/7036))": names `ProducerWeak`, which is now `ProducerPassive` ([#9931](https://github.com/moq-dev/moq/pull/9931), [#9964](https://github.com/moq-dev/moq/pull/9964)). Replace "On `Producer` and `ProducerWeak`:" with "On `Producer` and `ProducerPassive` (formerly `ProducerWeak`):", and "`ProducerWeak` has no async form, so await `kio::wait(|waiter| weak.poll_wanted_changed(waiter, last))`" with:
  > `ProducerPassive` has no async form, so await
  > `kio::wait(|waiter| passive.poll_wanted_changed(waiter, last))`.
- "`Pollable` merged into `Task`, and unused surface removed ([moq-dev/moq#4156](https://github.com/moq-dev/moq/pull/4156))": the sentence "`poll_used` and `poll_unused` return `Poll<Result<(), Closed>>` instead of `Poll<Option<()>>`, before their rename above." and "Match `Poll::Ready(Err(kio::Closed))` where you matched `Poll::Ready(None)`." describe an intermediate shape; both methods are gone (see "Used and unused renamed to wanted"). Drop those two sentences. Also replace "`Fan` with its `Hold<T>`, `WeakLock`, `Pollable`, and the public `Lock::downgrade` are gone." with:
  > `WeakLock`, `Pollable`, and the public `Lock::downgrade` are gone; `Fan` and `Hold<T>`
  > are replaced by `kio::hold()` (see "`Hold` holds every wake on the thread").

### Missing notes

#### Weak handles renamed to passive, `same_channel` renamed `is_clone`, and `Producer::close` returns `Closed` ([#9931](https://github.com/moq-dev/moq/pull/9931), [#9964](https://github.com/moq-dev/moq/pull/9964))

The handles that read a channel without counting as a producer or consumer are renamed:

- `ProducerWeak` is `ProducerPassive`, and `ConsumerWeak` is `ConsumerPassive`.
- `Producer::weak()` and `Consumer::weak()` are `passive()`.
- `ProducerWeak::produce()` is `ProducerPassive::upgrade()`.
- New: `ProducerPassive::consume_passive()` returns a `ConsumerPassive`.

`kio::Weak` and `Producer::downgrade()` are unchanged.

`same_channel` is `is_clone` on `Producer`, `Consumer`, `ProducerPassive`,
`ConsumerPassive`, `Shared`, and `Queue`, matching `Lock::is_clone`.

`Producer::close()` returns `Result<(), kio::Closed>` instead of `Result<(), Ref<'_, T>>`, so it
no longer hands back a guard on an already-closed channel. Call `read()` for the final state:

```rust
// before
if let Err(state) = producer.close() { inspect(&state); }
// after
if producer.close().is_err() { inspect(&producer.read()); }
```

### Auto-trait changes

- `Hold` lost `Send` and `Sync` (and its generic parameter): `kio::hold()` registers a thread-local hold ([#8293](https://github.com/moq-dev/moq/pull/8293)); intended (BREAKING.md 3.10). Already stated in "`Hold` holds every wake on the thread".

### Disposition

- Covered by `## Unreleased`: #8293, #7506, #7036, #7475, #4156
- Covered by the Missing notes above: #9931, #9964
- No note needed: #9770 (repository move back into `rs/kio`; `model` feature and `moq_net::time::EPOCH` are additive), #9495 (`Tasks::retain` never shipped in 0.6.4), #9029 (adds `Producer::is_closed`), #8741 (`kio::clock` runtime internals; `clock` not in 0.6.4), #8220 (`kio::clock::Instant` not in 0.6.4), #8298 (`Wall::MOQ_EPOCH` added then removed, never published), #7944 (adds `log::Writer::SEGMENT_HEAP`; `log` not in 0.6.4), #7607 (kio's wrappers already covered by the `async` entry; caller updates), #7218 (adds `clock::Clock`), #7334 (adds `clock::WallMap`), #7027 (adds `kio::clock`; the removed `_sim` feature and `coop::scope` were not in 0.6.4), #6993 (`kio::log` internals, not in 0.6.4), #7042 (adds `Bridge`), #6529 (internal), #4032 (internal waiter changes)

## rs/kio/macros (kio-macros 0.1.0 -> 0.7.x)

### Disposition

- No note needed: #9770 (source identical to the published kio-macros 0.1.0), #7506 (`wrapper` attribute already in 0.1.0), #7027 (`test` attribute already in 0.1.0)

## rs/moq-tokio (moq-tokio 0.19.38 -> 0.22)

0.19.38 ran QUIC on noq through web-transport-moq and kept the QUIC stack private: its `noq` module exported only `Error`. `quic::driver` and `quic::web` are new, and public only with the `test-support` feature ([#8957](https://github.com/moq-dev/moq/pull/8957)), which documents them as changing in any release. Entries about them are dropped below.

### Corrections to `## Unreleased`

- "Request opens are ordinary bidirectional opens ([#7894](https://github.com/moq-dev/moq/pull/7894))": drop. `quic::web` never shipped, and is test support now.
- "Transport cryptography uses rind": the `net` and `driver` features never shipped and are gone ([#8852](https://github.com/moq-dev/moq/pull/8852)), and rind 0.4 and the process provider replaced the `UnsupportedCpu` API ([#8432](https://github.com/moq-dev/moq/pull/8432), [#10027](https://github.com/moq-dev/moq/pull/10027)). Replace with:
  > ### Transport cryptography uses rind
  >
  > Remove the `aws-lc-rs` and `ring` Cargo features. Self-signed certificates and mDNS and
  > QUIC-LB authentication use rind. Wire formats are unchanged.
  >
  > `crypto` re-exports moq-crypto's `Provider`, `provider`, and `install_default`:
  >
  > - `crypto::provider()` returns rustls' process default, first installing rind's when none
  >   is installed, instead of falling back to aws-lc-rs or ring. To run on another provider,
  >   install it with `CryptoProvider::install_default` before anything calls this.
  > - `crypto::install_default()` returns `()` instead of `Result<(), Provider>`, and keeps a
  >   provider the process already installed. Replace `let _ = crypto::install_default();`
  >   with `crypto::install_default();`.
  > - `tls::Error::NoCryptoProvider` is removed.
  > - A failure to draw a self-signed certificate's random serial is `tls::Error::Rcgen`.
- "QUIC method names and polls match the transport layer": drop. Describes `quic::driver` and `quic::web`, which never shipped.
- "Native WebTransport implements moq-net's poll traits ([#7771](https://github.com/moq-dev/moq/pull/7771))": only the removal of the generic adapters is net; the rest describes `quic::web`. Replace with:
  > ### The generic transport adapters are removed ([#7771](https://github.com/moq-dev/moq/pull/7771))
  >
  > `transport::Session`, `transport::SendStream`, and `transport::RecvStream`, the wrappers
  > that ran any `web_transport_trait` session as MoQ, are removed with the `web_transport_trait`
  > dependency. Implement `moq_net::transport::poll` for a custom transport and pass it to
  > moq-net directly. `transport` now holds only `Transport`.
- "`connection::Observation` reports the transport and last connect ([#7776](https://github.com/moq-dev/moq/pull/7776))": drop. `Observation` is new since 0.19.38; its shape is in "`Client::connect` returns `Connecting`" below.
- "QUIC waits have caller-owned poll forms ([#7707](https://github.com/moq-dev/moq/pull/7707))": drop. `quic::driver` never shipped.
- "The iroh backend is removed ([#7345](https://github.com/moq-dev/moq/pull/7345))": `secret::load_or_create` and `quic::Resolved::gso_disabled` were never public in 0.19.38, and `settings` went with the whole module ([#8747](https://github.com/moq-dev/moq/pull/8747)). Replace the first sentence with:
  > The `iroh` feature and module are gone, with `Client::with_iroh` and `with_iroh_addrs`,
  > `server::Config::iroh`, `Server::iroh_endpoint` and `Listener::iroh_endpoint`,
  > `Transport::Iroh`, and `Error::Iroh` and `Error::IrohDisabled`.
- "QUIC handshake data needs no downcast ([#7028](https://github.com/moq-dev/moq/pull/7028))": drop. `quic::driver` never shipped.
- "Smaller default windows, which qmux shares ([#7624](https://github.com/moq-dev/moq/pull/7624))" and "The connection receive window is 128 MiB, and has a floor (#5878)": both describe intermediate values; the windows are 4 MiB each ([#9329](https://github.com/moq-dev/moq/pull/9329)), the constants were `pub(crate)` in 0.19.38, `tcp::Listener` is crate-private ([#9931](https://github.com/moq-dev/moq/pull/9931)), and `server::Request::with_quic_limits` and `quic::web` are new. Merge into one entry:
  > ### Smaller default windows, with a floor, which qmux shares ([#7624](https://github.com/moq-dev/moq/pull/7624), [#5878](https://github.com/moq-dev/moq/pull/5878))
  >
  > A QUIC connection defaults to a 4 MiB receive window, a 4 MiB stream receive window, and a
  > 4 MiB send window, down from 64 MiB, 4 MiB, and 16 MiB; the defaults are public as
  > `quic::DEFAULT_RECEIVE_WINDOW`, `DEFAULT_STREAM_RECEIVE_WINDOW`, and `DEFAULT_SEND_WINDOW`.
  > A `quic.receive_window` below 1 MiB fails with `Error::ReceiveWindowTooSmall`. Set the
  > `[quic]` windows explicitly to keep the old behavior, such as for a path whose
  > bandwidth-delay product exceeds them.
  >
  > Every qmux session (WebSocket, `tcp://`, `unix://`) starts at the `[quic]` windows and
  > stream count, and leases receive credit, so a stream can now fail as evicted. A `Server`
  > applies its `[quic]` to every qmux listener. `websocket::accept` reads it from
  > `websocket::Options::quic`; set it to your config's `quic.resolve()`.
- "`listen::LoadBalancer` has a `forward` field ([#7539](https://github.com/moq-dev/moq/pull/7539))": 0.19.38 had `quic::LoadBalancer { id, nonce }` in `listen::Config::load_balancer`, now replaced ([#6529](https://github.com/moq-dev/moq/pull/6529), [#8924](https://github.com/moq-dev/moq/pull/8924)). Replace with:
  > ### QUIC-LB settings are `[listen.lb]` ([#6529](https://github.com/moq-dev/moq/pull/6529), [#7539](https://github.com/moq-dev/moq/pull/7539), [#8924](https://github.com/moq-dev/moq/pull/8924))
  >
  > `listen::Config::load_balancer: Option<quic::LoadBalancer>` is `listen::Config::lb:
  > listen::LoadBalancer { id: Option<ServerId>, nonce: Option<usize>, forward }`, and
  > `quic::LoadBalancer` is removed. TOML `listen.lb_id` and `listen.lb_nonce` are `[listen.lb]`
  > `id` and `nonce`, and `--listen-quic-lb-id` / `--listen-quic-lb-nonce`
  > (`MOQ_LISTEN_QUIC_LB_*`) are `--listen-lb-id` / `--listen-lb-nonce` (`MOQ_LISTEN_LB_*`); the
  > released flags stop startup naming the new one. The new `forward` (`[listen.lb.forward]`)
  > forwards QUIC packets to the server their connection ID names; it defaults off.
- "`tls://` listeners verify client certificates ([#7358](https://github.com/moq-dev/moq/pull/7358))": drop. 0.19.38 had no `tls://` listener (`tcp::Config::tls` is new since #4816), and pinned `tls.peers` is gone ([#8957](https://github.com/moq-dev/moq/pull/8957)).
- "`Connection::allocator` ([#6751](https://github.com/moq-dev/moq/pull/6751))": drop. 0.19.38 had no `Connection::bandwidth`; `allocator()` is additive.
- "QUIC connections wait for the handshake": drop. `quic::driver` never shipped.
- "QUIC driver APIs follow their consumers": drop. `quic::driver` never shipped; the `moq_quic::Side` it names is now `kuic` and unpublished ([#9996](https://github.com/moq-dev/moq/pull/9996)).
- "qmux sessions are qmux 0.7 (#6231)": 0.19.38 already ran on qmux 0.7 (through `web_transport_trait`), and no moq-tokio API hands out a `qmux::Session` any more ([#9931](https://github.com/moq-dev/moq/pull/9931)). Replace with:
  > ### A WebSocket client must offer a QMux subprotocol (#6231)
  >
  > `websocket::accept` and the WebSocket listener refuse an upgrade without a QMux
  > subprotocol; the legacy `webtransport` format is gone.
- "MoQ sessions need the `net` feature (#6132)": drop. The `net` feature never shipped and is gone; see "Cargo features are gone" below.
- "`mdns::Secret` is `secret::Secret`, read from a file (#5910)": also `mdns::ct_eq` is private ([#9931](https://github.com/moq-dev/moq/pull/9931)). Append:
  > `mdns::ct_eq` is private; compare secrets with `rind::constant_time::verify`.
- "Dropping an unfinished send stream resets it (#5909)": drop. Names `quic::driver::SendStream` and `quic::web::SendStream`, which never shipped.
- "`jemalloc::tikv_jemallocator` is 0.7 (#6053)": the re-export is removed ([#8247](https://github.com/moq-dev/moq/pull/8247)). Replace with:
  > ### `jemalloc` exports an `Allocator` instead of tikv-jemallocator (#6053)
  >
  > `jemalloc::tikv_jemallocator` is removed. Install `moq_tokio::jemalloc::Allocator` as the
  > `#[global_allocator]`, or depend on `tikv-jemallocator = "0.7"` yourself.
- "Usage types come from usage-rs 7 (#6060)": `cli::usage_rs` does not exist; the re-export was removed ([#8247](https://github.com/moq-dev/moq/pull/8247)). Replace "and `cli::usage` is renamed `cli::usage_rs`" with "and the `cli::usage` re-export is removed".
- "QUIC limits are `moq_quic::Limits`, set through `Request::quic` (#5871)": 0.19.38 had no `set_quic_limits` or `QuicLimits`, and HEAD has no `Request::quic()`. Replace with:
  > ### `quic::Resolved` windows are plain numbers (#5871)
  >
  > `quic::Resolved`'s `receive_window`, `stream_receive_window`, and `send_window` are plain
  > `u64`s with the defaults filled in, and `quic.max_streams = 0` is refused.
- "Auth handles live in `connection::auth` (#5695)": drop. 0.19.38 had no `Auth` re-export and no `Connection::auth`.
- "Streams and datagrams take `SendOptions` (#5770, #5872)": drop. `quic::driver` never shipped.
- "The `noq` feature is `quic` (#5664)": the `quic` feature was removed too ([#8852](https://github.com/moq-dev/moq/pull/8852)). Replace with:
  > ### QUIC runs on kuic (#5664)
  >
  > The QUIC stack is MoQ's own kuic instead of noq. `Error::Noq` is `Error::Quic`, carrying a
  > `moq_tokio::quic::Error`, and the `noq` module is removed. A qlog directory gets one file per
  > endpoint instead of one per connection.
- "Workers are unpinned by default (#5688)": `with_pin` is removed. Replace the second sentence and the example with:
  > Set the `pin` field to keep pinning; `worker::Config::auto()` sizes the group to the
  > process's cores. The count is a `NonZeroU16` ([#10684](https://github.com/moq-dev/moq/pull/10684)).
  >
  > ```rust
  > let mut workers = moq_tokio::worker::Config::new(std::num::NonZeroU16::new(8).unwrap());
  > workers.pin = true;
  > ```
- "Accepted sessions return their driver task (#5562)": drop. `server::Request::ok()` returns `Session` again ([#6529](https://github.com/moq-dev/moq/pull/6529)), as in 0.19.38.
- "Config durations are optional": QUIC `keep_alive` is `ping_interval` ([#9876](https://github.com/moq-dev/moq/pull/9876)), and the timeouts that can be off take `cli::Bound` ([#9931](https://github.com/moq-dev/moq/pull/9931)). Replace with:
  > ### Config durations are optional
  >
  > Wrap durations in `Some(...)` for connect `race` and `resolution_delay`; QUIC
  > `ping_interval`; backoff `initial`; GOAWAY `handover`; and WebSocket `delay`, as a
  > `cli::Duration` (`Some(d.into())`). Connect `timeout`, listen `timeout`, QUIC
  > `idle_timeout`, and backoff `max` and `timeout` are `Option<cli::Bound>`: write `none`
  > (flags, env, TOML) or `Some(cli::Bound::NONE)` (code) where you used `0s` to turn one off.
  > `None` uses the default. A zero fails with `Error::ZeroBound`, `Error::IdleTimeoutRange`, or
  > `Error::PingIntervalZero`.
  >
  > A value set in code now wins over the parser default unless the flag or environment
  > variable was actually given. An unset backoff `timeout` retries forever instead of for 10
  > seconds ([#8265](https://github.com/moq-dev/moq/pull/8265)). TOML keys are unchanged.
- "A QUIC load-balancer nonce needs its server id (#5114)": the keys moved to `[listen.lb]` (above). Replace with:
  > `[listen.lb] nonce` without `id` fails to start, so set `id` next to it.
- "A client CA needs a QUIC or `tls://` listener": pinned `tls.peers` is gone ([#8957](https://github.com/moq-dev/moq/pull/8957)). Replace "with `listen.tls.root` or pinned `tls.peers`" with "with `listen.tls.root`".
- "`Transport` names WebTransport": add `Tls` ([#8928](https://github.com/moq-dev/moq/pull/8928)). Append:
  > A `tls://` session reports `Transport::Tls` (`"tls"`) instead of `Tcp`.
- "Custom sessions declare their request address": drop. `transport::Session` is removed (see "The generic transport adapters are removed").
- "`Redirect::resolve` is removed (#4854)": `connection::Goaway` is renamed ([#8954](https://github.com/moq-dev/moq/pull/8954)). Replace "`Redirect` and `Goaway` stay" with "`Redirect` stays, and `connection::Goaway` is `connection::Handover` (see below)".

### Missing notes

#### Cargo features are gone ([#8852](https://github.com/moq-dev/moq/pull/8852), [#8853](https://github.com/moq-dev/moq/pull/8853))

Every transport, mDNS, and qlog always compile. Delete `noq`, `websocket`, `tcp`, `uds`, `mdns`,
`qlog`, `_transport`, and `_certs` from `features = [...]`; Cargo errors on an unknown
feature. `qlog_supported()` and `Error::QlogUnsupported` are removed, since capture is always
available. The default features are now `env-filter`, `toml`, and `watch`.

#### `Client::connect` returns `Connecting`, and `Status` is gone ([#9979](https://github.com/moq-dev/moq/pull/9979), [#9150](https://github.com/moq-dev/moq/pull/9150), [#8370](https://github.com/moq-dev/moq/pull/8370), [#8954](https://github.com/moq-dev/moq/pull/8954))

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
`Phase` and its variants are `#[non_exhaustive]`, so a match also needs a `_` arm.

`Restart` is `moq_net::reconnect::Restart`, re-exported: `Restart::Wait` is removed, so use
`Restart::Handoff` or `Redial`. `connection::Goaway` is `connection::Handover`, the type of
`connect::Config::goaway`.

#### Clients and servers name peers by node, and drop the origin shortcuts ([#8959](https://github.com/moq-dev/moq/pull/8959), [#8266](https://github.com/moq-dev/moq/pull/8266), [#8461](https://github.com/moq-dev/moq/pull/8461), [#9477](https://github.com/moq-dev/moq/pull/9477))

- `Client::with_peer_hop(hop)` and `server::Request::with_peer_hop(hop)` are
  `with_peer_node(node)`, taking a `moq_net::NodeId`; `Request::peer_hop()` is
  `declared_node()`, returning `Option<moq_net::NodeId>`. The id the connection assigns
  the peer is `Connection::peer_node()`.
- `Client::with_origin(origin)` is removed: call
  `client.with_publisher(&origin).with_subscriber(origin)`.
- `Server::serve_consume(origin)` and `Server::serve_both(publish, subscribe)` are removed.
  Run the accept loop yourself: for each `listener.accept().await?`, call `with_publisher`
  and/or `with_subscriber`, then `ok().await`.

#### Accepting and refusing requests ([#7360](https://github.com/moq-dev/moq/pull/7360), [#6612](https://github.com/moq-dev/moq/pull/6612), [#9931](https://github.com/moq-dev/moq/pull/9931), [#9150](https://github.com/moq-dev/moq/pull/9150))

- `Listener::accept` returns `Result<Request>` instead of `Option<Request>`, and fails on a
  dead transport with the new `Error::Accept`. Replace `while let Some(r) = l.accept().await`
  with `loop { let r = l.accept().await?; ... }`.
- `server::Reject` is removed, and `Request::reject` takes a `moq_net::SessionError` and
  returns `()`: replace `request.reject(Reject::Unauthorized).await?` with
  `request.reject(SessionError::Unauthorized)`, and `Reject::App(code)` with
  `SessionError::App(code)`.
- `Server::local_addr` and `Listener::local_addr` return `Option<SocketAddr>`; `None` replaces
  `Err(NoBackend)`.

#### The listeners are reached only through `Server` ([#9931](https://github.com/moq-dev/moq/pull/9931), [#6960](https://github.com/moq-dev/moq/pull/6960), [#8912](https://github.com/moq-dev/moq/pull/8912))

`tcp::Listener`, `unix::Listener`, and `unix::PeerCred` are no longer public, and
`websocket::Listener::accept` is removed. Configure them through `server::Config` (`listen.tcp`,
`listen.unix` and its allowlist, `websocket`) and accept `server::Request`s from the
`Listener`. To serve WebSocket upgrades from your own HTTP server, call
`websocket::accept(io, options)`, which returns `(websocket::Setup, websocket::Driver)`; spawn
the driver.

#### QUIC settings: `ping_interval`, and congestion control by algorithm ([#9876](https://github.com/moq-dev/moq/pull/9876), [#8944](https://github.com/moq-dev/moq/pull/8944), [#6529](https://github.com/moq-dev/moq/pull/6529))

- `quic::Config::keep_alive` and `quic::Resolved::keep_alive` are `ping_interval`
  (`--quic-ping-interval`, `MOQ_QUIC_PING_INTERVAL`, `quic.ping_interval`). The old names still
  parse but fail startup naming the replacement.
- `CongestionControl::Loss` is `Cubic` and `Delay` is `Bbr`, now the default; `Unlimited` is
  new. Config and flags take `bbr`, `cubic`, or `unlimited`, and `loss` and `delay` fail at
  startup.
- `connect::Config::quic` and `listen::Config::quic` are removed: set `client::Config::quic`
  or `server::Config::quic`. `connect::Config::once` is removed: call
  `Client::with_reconnect(false)`.

#### QMux sessions take `quic.idle_timeout` and `quic.ping_interval` ([#10130](https://github.com/moq-dev/moq/pull/10130))

A set `quic.idle_timeout` (`--quic-idle-timeout`) now also closes a quiet WebSocket, `tcp://`,
`tls://`, or `unix://` session, and `quic.ping_interval` sets how long its peer may go unheard
before a probe; unset, QMux keeps a 30 s idle timeout rather than QUIC's 10 s, since its probes
wait behind TCP's retransmit backoff. A WebSocket session no longer pings every 5 s: it probes
at 3/10 of the idle timeout (9 s at the default), with WebSocket Pings on `qmux-00` and QMux
`QX_PING` on drafts 01 and later. Set `quic.ping_interval` to probe more often. With
`quic.idle_timeout = none` on both ends and `quic.ping_interval` unset, a quiet QMux session sends nothing, its 1 s RTT probe
included, so it reports no RTT; behind a proxy with its own idle limit (Cloudflare's is about
100 s), expect the proxy to close it.

#### `settings` and the whole-crate re-exports are removed ([#8747](https://github.com/moq-dev/moq/pull/8747), [#8247](https://github.com/moq-dev/moq/pull/8247))

- `moq_tokio::settings` (`Listen`, `Connect`, `Quic`, `Log`, `Iroh`) is removed. A binary that
  flattened them into a `#[derive(usage_rs::Config)]` registry uses the `SETTINGS_REGISTRY` its
  `#[derive(usage_rs::Cli)]` root generates.
- `moq_tokio::{moq_net, rustls, notify, jni}` are removed. Depend on `moq-net`, `rustls`,
  `notify`, and `jni` (Android) directly.
- `watch::Files::new` returns `moq_tokio::Result<Files>`, failing with the new `Error::Watch`.

#### Pinned TLS peers are removed ([#8957](https://github.com/moq-dev/moq/pull/8957))

`tls::Peers`, `tls::Listen::peers`, and `tls::Error::PeersWithRoots` are removed. Pin client
certificates with a CA in `listen.tls.root` and let the auth server grant them.

### Auto-trait changes

- `Connection` lost `UnwindSafe` and `RefUnwindSafe`: cause not traced without a build (a field it gained since 0.19.38, such as a moq-net auth or bandwidth handle, is not unwind-safe).
- `mdns::Discovery` lost `UnwindSafe` and `RefUnwindSafe`: its secret now carries the provider's SHA-256 primitives as `&'static dyn` rustls traits ([#10027](https://github.com/moq-dev/moq/pull/10027)), which are not unwind-safe; harmless. Documented, not restored (decided 2026-12-01). Add to moq-tokio's guide:
  > `Connection` and `mdns::Discovery` are no longer `UnwindSafe`; wrap them in `std::panic::AssertUnwindSafe` to move them into `catch_unwind`.

### Disposition

- Covered by `## Unreleased`: #7906, #7953 (`tls::Serve::peer`), #10027, #8432, #7873, #7984, #7771, #7345, #7624, #5878, #9329, #7539, #8924, #5910, #6060, #5871, #5664, #5688, #6529, #8265, #8371, #5350, #5312, #5146, #5114, #5006, #4854, #4608, #8928, #5907 (all with the corrections above)
- Covered by the Missing notes above: #8852, #8853, #9979, #9150, #8370, #8954, #8959, #8266, #8461, #7360, #6612, #9931, #6960, #8912, #9876, #8944, #8747, #8247, #8957, #10130
- No note needed, `quic::driver` and `quic::web` (never published; test support only): #10558 (also `client::Sim`, test support), #7894, #7855, #7707, #7028, #6837, #6809, #6950, #5909, #5872, #5770, #5711, #5690, #5817, #7490, #7334, #7925, #7258, #6719, #6602, #8167, #8527, #9152, #8302, #8392, #7449, #7347, #7045, #5926, #6528, #6132, #4709, #4614
- No note needed, moq-tokio only follows moq-net, kio, kuic, or moq-crypto, whose guides cover the types it passes through: #9965, #9954, #9967, #9996, #9848, #9900, #9800, #9874, #9719, #9794, #9777, #9770, #9720, #9687, #9686, #9565, #9490, #9467, #9409, #9362, #9386, #9316, #9265, #9251, #9155, #9151, #9054, #9053, #9041, #8965, #8908, #8910, #8961, #8850, #8845, #8838, #8638, #8739, #8772, #8771, #8741, #8660, #8618, #8545, #8443, #8516, #8458, #8444, #8375, #8220, #8369, #8276, #8300, #8267, #8063, #8088, #8023, #8122, #8229, #8082, #8054, #8007, #8003, #7959, #7806, #7607, #7678, #7729, #7090, #7803, #7752, #7597, #7489, #7535, #7494, #6996, #7027, #7036, #6994, #7172, #7042, #6753, #6843, #6751, #6834, #6177, #6744, #6749, #6754, #6464, #6633, #6109, #6138, #6454, #6498, #6470, #6298, #6522, #6409, #6487, #6467, #6176, #6111, #5930, #5987, #5732, #5681, #5083, #5087, #4904, #4822, #4916, #4917, #4262, #4942, #4741, 8c62e88b27, #4384, #4032, #4242, #3939, #4912, #4816 (the `tls://` listener is new)
- No note needed, behavior only: #9515, #9398, #9328, #9055 (relay config), #9038, #8595, #8614 (`Request::within` never shipped), #8478, #8330, #8224, #7462, #7123, #6956 (`Incoming` never shipped), #6661, #6162, #5484, #5284, #4180, #7776 (`Observation` is new), #7358 (`tls://` is new), #5562 (`Request::ok()` returns `Session`, as in 0.19.38), #5695 (0.19.38 had no root `Auth` or `Connection::auth`)

## rs/moq-uring (moq-uring 0.0.26 -> 0.22)

0.0.26 ran on noq and implemented `web_transport_trait`; many `## Unreleased` entries describe intermediate `main` APIs (moq-quic driver names, `poll_open_request`, `quic::driver::*` paths) that no release had. The corrections below restate each against 0.0.26.

### Corrections to `## Unreleased`

- "Request opens are ordinary bidirectional opens ([#7894](https://github.com/moq-dev/moq/pull/7894))": drop. `quic::web::Session::poll_open_request` was added and removed on `main` ([#6409](https://github.com/moq-dev/moq/pull/6409), #7894); 0.0.26 never had it.
- "Transport cryptography uses rind": overturned by [#8432](https://github.com/moq-dev/moq/pull/8432) (no `quic::Error::UnsupportedCpu`, no `?` after `provider()`) and [#10027](https://github.com/moq-dev/moq/pull/10027) (process provider). Replace with:
  > ### Transport cryptography runs on the process's rustls provider
  >
  > QUIC reset and token keys and the TLS configs moq-uring builds use rustls' process-default
  > provider, installing rind as that default when none is installed. Build caller-supplied
  > rustls configs on `moq_crypto::provider::provider()` or `moq_tokio::crypto::provider()`,
  > or pin rind with `moq_crypto::provider::rind()`. A dial on a shared endpoint whose TLS
  > config was built on a different `Arc<CryptoProvider>` is refused; build dial configs from
  > `Endpoint::provider()`, or set `endpoint::Config::provider`. No wire format changes.
- "QUIC method names and signatures match the core and Tokio driver": `read_datagram`, `stopped`, `send::Finished`, and the `poll_lease` `&mut Context` form never shipped (0.0.26 used `web_transport_trait`'s polls), and `quic::Error::Limits` was not in 0.0.26. Replace with:
  > Construct an endpoint with `quic::Endpoint::new(config, socket)` instead of
  > `new(socket, config)`. `quic::Connection::remote_addr()` is `remote_address()`, and
  > reports the live peer address, following migration instead of caching the handshake
  > address. `Connection::close(code, reason)` takes a `VarInt` code and a UTF-8 `&str`.
- "Native WebTransport implements moq-net's poll traits ([#7771](https://github.com/moq-dev/moq/pull/7771))" and "QUIC waits have caller-owned poll forms ([#7707](https://github.com/moq-dev/moq/pull/7707))": both describe removing a `transport::Session::new` wrapper, generic adapters, and sealed `Grouped` traits that 0.0.26 never had, and `reject` taking an `http::StatusCode` (it takes a `u16`) and `web::proto::ConnectResponse` (`proto` is a private alias of the `web-transport-proto` crate). Drop the #7707 entry and replace the #7771 entry with:
  > ### Connections and WebTransport sessions implement moq-net's poll traits ([#7707](https://github.com/moq-dev/moq/pull/7707), [#7771](https://github.com/moq-dev/moq/pull/7771))
  >
  > `quic::Connection` and `quic::web::Session` no longer implement `web_transport_trait`;
  > the dependency is gone. Their opens, accepts, datagram receive, and close waits are
  > inherent `poll_*` methods taking `&self` and a caller-owned `&kio::Waiter`, and opens take
  > a `send::Options { group, priority }` with full `i64` priorities. Hand a session to
  > moq-net as `transport::Local::new(session)`; `web::Session::raw(connection)` wraps a raw
  > QUIC connection. Custom transports implement `moq_net::transport::poll` directly.
  >
  > Use `quic::web::send::Stream` and `quic::web::recv::Stream` (and `quic::send::Stream` /
  > `quic::recv::Stream` on a raw connection) instead of `SendStream` and `RecvStream`. Their
  > errors are `send::Error` and `recv::Error`. `finish(self)` returns a `send::Finished`,
  > which can be awaited for acknowledgement or a peer stop; `reset(self, code)` and
  > `stop(self, code)` consume their stream. Each stream exposes its ID as `id()`.
  >
  > `web::Request::request()` returns a `web::ConnectRequest`: read `url` and
  > `protocols` there instead of `Request::url()` and `protocols()`. `Request::connection()`
  > names the underlying QUIC connection. `Request::respond` takes
  > `impl Into<web::ConnectResponse>` and requires status OK, replacing
  > `web::Response`; `reject` takes `impl Into<web::ConnectResponse>` with a 4xx or 5xx
  > status, so an `http::StatusCode` or a response carrying headers such as `Retry-After`,
  > replacing `web::Rejected`.
  >
  > A receive stream's `closed()` observes an empty FIN without a read; when there is
  > payload, read it before waiting for close. Invalid stream error codes fail as
  > `InvalidReset` or `InvalidStopped` rather than looking like a clean end.
- "`peer_chain` is `peer_identity` ([#7028](https://github.com/moq-dev/moq/pull/7028))": names `quic::driver::Connection`, which is not a public path; 0.0.26's was `quic::Connection`, returning `Option<Vec<Vec<u8>>>`. Replace the first line with:
  > `quic::Connection::peer_chain()` is now `peer_identity()` and returns
  > `Option<Vec<CertificateDer<'static>>>`, mirroring moq-tokio.
- "Smaller default windows ([#7624](https://github.com/moq-dev/moq/pull/7624))": compares against intermediate moq-quic defaults, states a 1 MiB stream window where `quic::transport::Config` now defaults to 4 MiB, and names `quic::driver::recv::Stream::received_reset` and `quic::web::RecvStream`, which are not the final names. Replace with:
  > `quic::transport::Config::default()` sets explicit flow control: 1024 streams of each
  > kind, a 4 MiB connection window, a 4 MiB stream window, and 4 MiB of unacknowledged
  > outgoing data, where 0.0.26 took noq's built-in windows. Set `limits` to change them. A
  > receive stream evicted to free a stuck connection window fails with `Error::Evicted`.
- "QUIC early data is disabled": names `moq-quic`, now `kuic` ([#9996](https://github.com/moq-dev/moq/pull/9996)). Replace "The shared moq-quic core" with "kuic".
- "QUIC receive chunks are ordered": drop. It describes `moq_quic::RecvStream::read()`, which is not moq-uring API, and states moq-uring's API is unchanged.
- "`udp::Transmit` is built with `Transmit::new` (#6400)": 0.0.26's `Transmit` also had `len`, now removed. Replace "Replace `Transmit { to, segment, ecn }`" with "Replace `Transmit { to, len, segment, ecn }`", and append "The buffer's length is the transmit's length."
- "Timers run on `kio::clock`": `quic::handshake::Info` did not exist in 0.0.26. Drop ", and `quic::handshake::Info::deadline` is one".
- "Datagrams take `SendOptions` (#5770, #5872)": the type is `quic::send::Options`, and 0.0.26 sent datagrams through `web_transport_trait`'s `poll_send_datagram`. Replace with:
  > `quic::Connection::send_datagram` and `quic::web::Session::send_datagram` take the payload
  > and a `send::Options { group, priority }`, and never block; pass
  > `send::Options::default()` for an ungrouped datagram.
- "QUIC limits are `moq_quic::Limits` (#5871)": 0.0.26 had `quic::Transport::max_streams`, not a `Limits` with `WindowRange`/`StreamsRange`, and `moq_quic` is now `kuic`. Replace with:
  > `quic::Limits` is `kuic::Limits`, where each `None` field keeps that limit's default, and
  > `quic::transport::Config::limits` replaces `quic::Transport::max_streams`
  > (`limits.max_streams`). `Connection::set_limits` and `web::Session::set_limits` change a
  > running connection's limits, failing with `quic::LimitsError`.
- "The `noq` feature is `quic` (#5664)": names `moq-quic`, now `kuic`, and misses the `qlog` feature's removal ([#8853](https://github.com/moq-dev/moq/pull/8853)). Replace with:
  > The QUIC stack is kuic instead of noq. Rename the `noq` cargo feature to `quic`, and drop
  > the `qlog` feature: qlog support always compiles. A qlog directory gets one file per
  > endpoint and one per dial instead of one per connection.
- "The server config takes a rustls config (#5312)": its migration path, `identity.server(&alpns, client_auth)?`, is gone: [#8300](https://github.com/moq-dev/moq/pull/8300) removed `quic::Identity`. Replace with:
  > `quic::server::Config` drops `identity`, `alpn`, and `client_auth` (and `ClientAuth`)
  > for one `tls: Arc<rustls::ServerConfig>`, and `Config::new` takes it. Build the rustls
  > config yourself, with its ALPNs and client verifier, on the provider described in
  > "Transport cryptography runs on the process's rustls provider".

### Missing notes

#### `quic::Transport` is `quic::transport::Config`, and congestion is a `kongest` factory ([#7045](https://github.com/moq-dev/moq/pull/7045), [#8944](https://github.com/moq-dev/moq/pull/8944), [#9876](https://github.com/moq-dev/moq/pull/9876), [#9931](https://github.com/moq-dev/moq/pull/9931))

- `quic::Transport` is `quic::transport::Config`.
- `idle_timeout` is an `Option<Duration>`; use `None` for no idle timeout, where zero was.
- `keep_alive` is `limits.ping_interval`. `None` (the default) now derives it from the
  effective idle timeout instead of sending none; zero is refused.
- `max_streams` is `limits.max_streams` (see "QUIC limits are `kuic::Limits`").
- `quic::Congestion` is removed: `congestion` is an `Arc<dyn kongest::Factory + Send + Sync>`.
  `Congestion::Delay` is `Arc::new(kongest::bbr3::Config::default())`, now the default, and
  `Congestion::Loss` (0.0.26's default) is `Arc::new(kongest::cubic::Config::default())`.
- New: `handshake_timeout` and `mtu_discovery`.

#### Client dials take a rustls config and a destination ([#7045](https://github.com/moq-dev/moq/pull/7045), [#8300](https://github.com/moq-dev/moq/pull/8300))

`quic::client::Config::new(peer, server_name)` is `Config::new(tls: Arc<rustls::ClientConfig>)`;
its `peer`, `server_name`, `alpn`, `verify`, `roots`, `system_roots`, and `identity` fields are
replaced by `tls`, which carries ALPNs, roots, verification, and the client certificate.
`quic::Identity` is removed. The destination moves to the call:
`client::connect(socket, &config, remote, server_name)` and
`Endpoint::connect(&config, remote, server_name)`.

#### `quic::Error` no longer carries TLS and WebTransport failures ([#8167](https://github.com/moq-dev/moq/pull/8167))

`quic::Error::{Tls, Web, Http3}` are removed. WebTransport handshake and session failures are
`quic::web::Error` (with `web::HandshakeError`), which wraps a `quic::Error` as
`web::Error::Connection`.

#### `endpoint::Config` gains admission and reset settings ([#8003](https://github.com/moq-dev/moq/pull/8003), [#5910](https://github.com/moq-dev/moq/pull/5910))

`quic::endpoint::Config` gains `admission` (moq-net's `server::Admission`), `handshake`,
`reset_secret`, and `provider`. Build it with `..Default::default()` to keep the defaults.

#### Datagram sends have their own error ([#10558](https://github.com/moq-dev/moq/pull/10558))

`quic::Connection::send_datagram` returns `quic::datagram::Error { TooLarge, Unsupported,
Connection }`, and `quic::send::Error` has no datagram variants. A lost connection is
`datagram::Error::Connection` with its reason. `quic::web::Session::send_datagram` reports a
session or application close as the close itself, `web::Error::Closed` (or `web::Error::Http3`
for an HTTP/3 code naming no WebTransport code), and any other connection loss as
`web::Error::Datagram`.

#### Smaller removals ([#8247](https://github.com/moq-dev/moq/pull/8247), [#5843](https://github.com/moq-dev/moq/pull/5843))

- The `moq_uring::url` re-export is removed; depend on `url` directly.
- `udp::Packet::payload_mut` and `segments` are removed; read the payload with `payload()`.

### Disposition

- Covered by `## Unreleased`: #7873, #7984, #10027, #8432 (crypto, corrected), #7894 (dropped: never published), #7855 (method names, corrected), #7771, #7707, #7028, #7624, #6837, #6176, #5926, #7027 (timers on `kio::clock`), #5770, #5872, #5871, #5664, #8853, #5688, #5312, #9996 (`moq-quic` renamed `kuic` in the corrections)
- Covered by the Missing notes above: #7045, #8944, #7258, #6602 (congestion configs), #9876, #7347 (`ping_interval`), #9931, #8300, #8167, #8003, #5910, #8247, #10558 (datagram error; its `reject` change is in the #7771 correction, and its `ConnectRequest` builders never shipped)
- No note needed: #9967, #9848, #9874, #9719, #9720, #9686, #9565, #9398, #9329, #9328, #9150, #9152, #9053, #9041, #8959, #8957, #8961, #8852, #8845, #8638, #8739, #8660, #8527, #8220, #8265, #8266, #8267, #8088, #8014, #7806, #7607, #7678, #7729, #7345, #7490, #7334, #6950, #7172, #7042, #6751, #6809, #6749, #6633, #6529, #6298, #6409, #5878, #5817, #5681, #5711, #5690, #5083, #4904, #4709, #4614, #4262, #4032, #4156 (caller updates, behavior, or surface added and changed on `main` after 0.0.26; the net result is in the notes above)

## rs/kuic-sock (moq-sock 0.2.0 -> kuic-sock 0.1.0)

### Corrections to `## Unreleased`

- "A shard group binds in one call (#5688)": names `cid` and `CID_LEN`, which 0.2.0 never had (it had `shard::cid_prefix`), and `moq_quic::RandomConnectionIdGenerator::set_shard`, whose crate is now `kuic` ([#9996](https://github.com/moq-dev/moq/pull/9996)); it also omits that the steering filter reads a new connection ID encoding (#5638), so IDs built from `cid_prefix` no longer steer. Replace with:
  > `shard::Group`, `Member`, `Claim`, and `cid_prefix` are gone. `shard::bind(addr, count)`, or
  > `shard::Config::new(addr, count).bind()`, binds every member and returns the complete
  > `Bound` group in place of `Group::acquire`, `Member::bind`, and `Group::complete`; take
  > sockets from it with `member()` as before.
  >
  > The steering filter reads 8-byte connection IDs whose first byte is congruent to the
  > member's `Shard::index` modulo `Shard::count` and whose fourth byte has both bits of `0x18`
  > set; other short-header packets are balanced by source address. Issue IDs with
  > `kuic::RandomConnectionIdGenerator::set_shard(index, count)` instead of a first byte from
  > `cid_prefix`.
  >
  > ```rust
  > let mut bound = kuic_sock::shard::bind(addr, count)?;
  > while let Some(socket) = bound.member()? {
  > 	// serve socket
  > }
  > ```

### Missing notes

- [#10066](https://github.com/moq-dev/moq/pull/10066) renames the crate. Add, first:
  > `moq-sock` is now `kuic-sock`, sharing `kuic`'s minor from `0.1.0`; `moq-sock` stops at
  > `0.2.x`. Depend on `kuic-sock = "0.1"` and replace `moq_sock::` paths with `kuic_sock::`.
  > moq-tokio and moq-uring items that name its types (`server::Admission`,
  > `worker::Workers::sockets`, `udp::Bound::Member`, and the rest `BREAKING.md` lists) now
  > name `kuic_sock` types.

### Disposition

- Covered by `## Unreleased`: #5688 (corrected above)
- Covered by the Missing notes above: #10066
- No note needed: #9996 (caller rename only), #8957, #8461, #8088 (removed `udp`/ICMP, `fast-apple-datapath`, and `classify` surface added on `main` after 0.2.0, which shipped only `bind`, `cpu`, and `shard`), #8122 (caller rename), #7475 (WASM target removal; no API change on native targets), #5664 (caller only)

## rs/qmux (qmux 0.7.0 -> 0.8)

### Corrections to `## Unreleased`

- "TLS cryptography uses rind": overturned. [#8432](https://github.com/moq-dev/moq/pull/8432) removed `Error::UnsupportedCpu` and the `?` after `provider()`, [#10027](https://github.com/moq-dev/moq/pull/10027) made `provider()` return rustls' process default, and [#9777](https://github.com/moq-dev/moq/pull/9777) replaced native roots with the platform verifier. Replace with:
  > ### TLS runs on the process's rustls provider, and `wss://` uses the platform verifier
  >
  > A default `wss://` connection verifies the server through `rustls-platform-verifier` (the
  > OS trust store) instead of tokio-tungstenite's native roots; on Android, initialize
  > `rustls-platform-verifier` first, or pass your own config with `ws::Client::with_tls`.
  > Its TLS config is built on rustls' process-default provider, and rind is installed as
  > that default when none is. Install another provider before building any MoQ config if you
  > want it. Build caller-supplied TLS configs on `moq_crypto::provider::provider()` (or
  > `moq_tokio::crypto::provider()`), or on `moq_crypto::provider::rind()` to pin rind.
  > No QMux or WebSocket wire format changes.
- "`RecvStream` leases its credit ([#7624](https://github.com/moq-dev/moq/pull/7624))" and "`RecvStream` reads through moq-net leases (#5878)": the second says credit returns as it reads and nothing is evicted, which #7624 overturned. Drop the #5878 entry and replace the #7624 entry with:
  > ### `RecvStream` leases its reads and their credit ([#5878](https://github.com/moq-dev/moq/pull/5878), [#7624](https://github.com/moq-dev/moq/pull/7624))
  >
  > `RecvStream` implements moq-net's lease-based `poll::RecvStream`: read with `read_chunk` or
  > `poll_lease` in place of web-transport-trait's `read`. A lease (`RecvLease`) keeps its bytes'
  > connection credit until `Lease::release`, so `Config::limits.receive_window` bounds what
  > incomplete messages hold together. When they fill it and no reader can progress, the
  > lowest priority stream is evicted and its next lease fails with `Error::Evicted`;
  > `RecvStream::poll_reset` completes with `Error::Evicted` too, so a reader that stopped
  > reading still learns of it. A `receive_window` below moq-net's
  > `transport::MIN_RECEIVE_WINDOW` (1 MiB) is refused with `Error::ReceiveWindowTooSmall`,
  > and a lease past the window fails with `Error::LeaseTooLarge`. `Session::set_limits`
  > changes the windows and stream counts of a running session.
- "Framing belongs to session establishment": names `uds` (now `unix`, [#9931](https://github.com/moq-dev/moq/pull/9931)), a `split` that custom transports no longer have ([#7494](https://github.com/moq-dev/moq/pull/7494)), top-level `receive_window`/`stream_receive_window` fields and directional stream counts that moved into one `limits` ([#7045](https://github.com/moq-dev/moq/pull/7045)), and a `SendStream::reset_at` that 0.7.0 never had. Replace with:
  > ### Framing belongs to session establishment, and flow control is one `Limits`
  >
  > Wrap byte streams with `transport::Stream::new(io)` and pass the sole `Config` to
  > `Session::connect` or `Session::accept`; wrapping no longer starts I/O, and
  > `transport::StreamReader` and `StreamWriter` are gone. A custom `Transport` is poll-based:
  > implement `bind(&Config)`, `poll_recv`, `poll_ready`, `send`, `poll_flush`, and
  > `poll_close` in place of `split` and the `Writer`/`Reader` traits.
  > Replace `tcp::Config` and `uds::Config` builders with `tcp::connect(addr, config)`,
  > `tcp::accept(stream, config)`, `unix::connect(path, config)`, and
  > `unix::accept(stream, config)`. Set version, protocol, handshake timeout, and flow
  > control on that one `Config`. TLS and WebSocket retain `with_session_config`.
  >
  > Flow control moves into `Config::limits`, a `qmux::Limits` whose fields are
  > `Option<NonZeroU64>` (`None` takes the default): `max_data` becomes
  > `limits.receive_window`, the three `max_stream_data_*` windows become one
  > `limits.stream_receive_window`, and `max_streams_bidi` and `max_streams_uni` become one
  > `limits.max_streams`, applied to each direction (take the larger if they differed). A
  > stream count past 2^60 or a window past a QUIC varint fails with `Error::Limits`.
  > `max_idle_timeout` (milliseconds) becomes `idle_timeout: Option<Duration>`.
  > Set `max_datagram_frame_size` to `Some(bytes)` or `None` to disable it; `Some(0)` is
  > refused.
  >
  > Replace `ALPNS` with `Version::ALL.iter().map(|version| version.alpn())`. Replace
  > `Config::negotiated` with `Config::new(version)` and set `protocol` to
  > `Protocol::Negotiated(name)` when appropriate.
- "Sessions implement moq-net's poll traits (#6231)": "runs on moq-quic's stream state machine" names `moq-quic`, now `kuic` ([#9996](https://github.com/moq-dev/moq/pull/9996)), and `SendStream::set_priority` moved to send groups. Replace the first two sentences with:

  > qmux moved into the moq repository and runs on kuic's stream state machine.
  > `Session`, `SendStream`, and `RecvStream` implement `moq_net::transport::poll` in place of
  > `web_transport_trait`.

  And append:

  > Set a stream's priority through its group (`poll::Session::send_group`, whose result is
  > optional) in place of web-transport-trait's `set_priority`.
- "`ws::Upgraded` takes the negotiated subprotocol, and fails loud (#6231)": `Upgraded::new` now takes the raw upgraded IO rather than a `WebSocketStream` ([#8300](https://github.com/moq-dev/moq/pull/8300)), and `connect`/`accept` are `async` and return the driver ([#8054](https://github.com/moq-dev/moq/pull/8054), [#7494](https://github.com/moq-dev/moq/pull/7494)). Replace with:
  > `Upgraded::new(ws)` and `with_alpn(alpn)` merge into `Upgraded::new(io, alpn)`, where `io`
  > is the raw upgraded connection (`AsyncRead + AsyncWrite + Unpin`) holding only WebSocket
  > frames; qmux runs the WebSocket framing itself, so don't wrap it in a
  > `WebSocketStream`. `Upgraded::connect` and `accept` are `async`, return once the peer's
  > transport parameters arrive, and return `Result<(Session, Driver<_>), Error>`, refusing a
  > subprotocol that names no QMux version with `Error::InvalidProtocol`.
- "`Config` collapses the stream windows and makes timers optional (#6231)": the merged window now lives at `limits.stream_receive_window` ([#7045](https://github.com/moq-dev/moq/pull/7045)), and `Some(Duration::ZERO)` is refused for `handshake_timeout` too ([#9931](https://github.com/moq-dev/moq/pull/9931)). Replace with:
  > `idle_timeout` (formerly `max_idle_timeout`, milliseconds), `handshake_timeout`, and
  > `rtt_interval` become `Option<Duration>`, with `None` disabling each; `Some(Duration::ZERO)`
  > is refused with `Error::InvalidConfig`. Set `Config::handshake_timeout` before passing it
  > to the TCP or Unix entry point. (The stream windows are under "Framing belongs to session
  > establishment, and flow control is one `Limits`".)
- "`Error` carries plain codes (#6231)": names `ConnectionClosed`, renamed `ApplicationClosed` ([#9931](https://github.com/moq-dev/moq/pull/9931)), and `ws::KeepAlive`, removed ([#10130](https://github.com/moq-dev/moq/pull/10130)). Replace with:
  > `Error::ConnectionClosed { code, reason }` is `Error::ApplicationClosed { code, reason }`.
  > It, `ConnectionReset`, `StreamReset`, and `StreamStop` carry `u64` codes in place of
  > `VarInt`. `InvalidFrameType`, `InvalidStreamId`, `DuplicateParam`, `Short`, and
  > `UnexpectedProtocols` are removed: malformed input surfaces as `FrameEncoding`,
  > `ProtocolViolation`, or `TransportParameter`. `DatagramTooLarge`, `Evicted`,
  > `ReceiveWindowTooSmall`, `LeaseTooLarge`, and `Limits` are new, and `InvalidConfig`
  > reports a configuration the session cannot run with, such as a zero timer. `Error::WebSocket` wraps an
  > opaque `qmux::WebSocketError` instead of a tungstenite error.
- "`StreamId` and `StreamDir` are no longer exported (#6231)": "moq-quic's state machine" is now kuic's ([#9996](https://github.com/moq-dev/moq/pull/9996)). Replace "Stream identity is internal to moq-quic's state machine" with "Stream identity is internal to kuic's state machine".

### Missing notes

#### Cargo features are gone ([#8852](https://github.com/moq-dev/moq/pull/8852))

The `tcp`, `tls`, `uds`, `ws`, and `wss` features, and the default set, are removed: every
transport always compiles, and `unix` exists on Unix. Drop `features = [...]` and
`default-features = false` from the `qmux` dependency, or Cargo fails to resolve it.

#### A session runs on a driver you spawn ([#7494](https://github.com/moq-dev/moq/pull/7494))

qmux no longer spawns tasks. Every entry point (`Session::connect`/`accept`,
`tcp::connect`/`accept`, `unix::connect`/`accept`, `tls::Client::connect`,
`tls::Server::accept`, `ws::Client::connect`, `ws::Server::accept`, and
`ws::Upgraded::connect`/`accept`) returns `(Session, Driver<_>)`. Spawn the driver, or the
session makes no progress:

```rust
let (session, driver) = qmux::tcp::connect(addr, qmux::Config::default()).await?;
tokio::spawn(driver);
```

`transport::Stream` now requires `T: Unpin`; box a `!Unpin` stream.

#### WebSocket builders name no tungstenite type, and keep-alive follows the session ([#8247](https://github.com/moq-dev/moq/pull/8247), [#8300](https://github.com/moq-dev/moq/pull/8300), [#9876](https://github.com/moq-dev/moq/pull/9876), [#10130](https://github.com/moq-dev/moq/pull/10130))

- `ws::tokio_tungstenite` and `ws::tungstenite` re-exports are removed. Depend on
  `tokio-tungstenite` directly if you still need it.
- `ws::Client::with_config` and `ws::Server::with_config` (a tungstenite
  `WebSocketConfig`) are removed.
- `ws::Client::with_connector(tokio_tungstenite::Connector)` is
  `ws::Client::with_tls(Arc<rustls::ClientConfig>)`.
- `ws::KeepAlive` and `with_keep_alive` on `ws::Client`, `ws::Server`, and `ws::Upgraded`
  are removed. Drop the call. A `qmux-00` session pings at the WebSocket layer on its own,
  probing at 3/10 of `Config::idle_timeout` (or at `limits.ping_interval`) and closing after
  `idle_timeout` without a frame; drafts 01 and later carry their own probe and idle timeout
  and send no WebSocket Ping.

#### `tls::Server` builds its ALPN list itself ([#9931](https://github.com/moq-dev/moq/pull/9931))

`tls::Server` ignores the `rustls::ServerConfig`'s `alpn_protocols` and builds them from
`with_protocol(alpn, &[version])` / `with_protocols(...)` (plus `require_protocol()`), as
`ws::Server` does. With none set, it accepts only the bare `qmux-0X` ALPNs. Move ALPNs you set
on the rustls config to those builders.

#### `TcpStats` is replaced by `tcp::stats` ([#6855](https://github.com/moq-dev/moq/pull/6855), [#10684](https://github.com/moq-dev/moq/pull/10684))

`qmux::TcpStats` is no longer public. `qmux::tcp::stats(&stream)`, given a tokio `TcpStream`, returns the same statistics
as a `SharedSocketStats` on every platform: `Some` on Linux and macOS, `None` elsewhere.

### Disposition

- Covered by `## Unreleased`: #7624, #6528, #5878, #7873, #7984 (all corrected above), #7045, #8054, #9996, #9777, #10027, #8432 (via the corrections above)
- Covered by the Missing notes above: #8852, #7494, #8247, #8300, #9876, #9931, #6855, #10130
- No note needed: #9770, #9720, #9686, #9565, #9398, #9328, #9150, #9152, #9041, #8851, #8739, #8660, #8392, #8220, #8265, #8267, #8003, #7894, #7707, #7490, #7027, #6950, #7042, #6753, #6751, #6809, #6749, #6454, #6409 (internal, or surface added and changed on `main` after 0.7.0, which exposed web-transport-trait only), #8912 (additive `transport::WsTransport`), #8957 (removed `Config::fixed_receive_window`, never in 0.7.0), #8930, #8845 (`SendStream`'s moq-net trait shape; generic callers unaffected), #8707 (additive `fuzz` feature), #7358 (additive `tls::Session` accessors)

## js/qmux (@moq/qmux 0.3.5 -> 0.4)

### Corrections to `## Unreleased`

- "Receive windows and explicit disabled values": says "directional stream counts remain separate", overturned by [#8928](https://github.com/moq-dev/moq/pull/8928), and "number milliseconds in `idleTimeout`", overturned by [#8295](https://github.com/moq-dev/moq/pull/8295). Replace with:
  > ### Receive windows, one stream limit, and `Duration` timeouts
  >
  > Rename `maxData` to `receiveWindow`. Replace `maxStreamDataBidiLocal`,
  > `maxStreamDataBidiRemote`, and `maxStreamDataUni` with one `streamReceiveWindow` for every
  > stream, and `maxStreamsBidi` and `maxStreamsUni` with one `maxStreams`, the number of
  > streams the peer may open in each direction (take the larger if they differed; the
  > default stays 100). Replace bigint milliseconds in `maxIdleTimeout` with an `@moq/clock`
  > `Duration` in `idleTimeout`, or `null` to disable it: `{ idleTimeout: Duration.secs(30) }`.
  > New `handshakeTimeout` (a `Duration`, default 10 s, or `null` to wait indefinitely) bounds
  > how long `ready` waits for the peer's transport parameters. Durations must be positive;
  > zero is refused. Sizes and counts (`maxStreams`, `receiveWindow`, `streamReceiveWindow`,
  > `maxRecordSize`, `maxDatagramFrameSize`) are safe-integer numbers, not bigints: write
  > `65536`, not `65536n`. Set `maxDatagramFrameSize` to a positive number or `null` to disable
  > it, replacing zero. Removed or unknown config keys throw `Unsupported QMux config setting`, and
  > malformed values are refused before transport setup; an optional field set to `undefined`
  > uses its default.

### Missing notes

#### `Session` is a named export, and `install()` is gone ([#8296](https://github.com/moq-dev/moq/pull/8296), [#8461](https://github.com/moq-dev/moq/pull/8461))

`import Session from "@moq/qmux"` becomes `import { Session } from "@moq/qmux"`.

`install()` and `InstallOptions`, which set `Session` as the global `WebTransport` polyfill, are
removed. Construct `Session` directly, or assign it yourself:

```ts
import { Session } from "@moq/qmux";
globalThis.WebTransport ??= Session;
```

#### `session.datagrams` is a plain `WebTransportDatagramDuplexStream` ([#7256](https://github.com/moq-dev/moq/pull/7256))

`session.datagrams` is typed `WebTransportDatagramDuplexStream`, without the `Datagrams` class's
`push`, `setMaxDatagramSize`, and `close` mutators; the session owns delivery, the negotiated
size, and teardown. Use `readable`, `writable`, and `maxDatagramSize`. Setting
`incomingMaxAge` or `outgoingMaxAge` to anything but `null`, or `outgoingHighWaterMark` to
anything but 1024, throws `NotSupportedError` instead of being ignored, and
`incomingHighWaterMark` applies to later arrivals at once (below 1 clamps to 1; negative or
`NaN` throws `RangeError`).

#### `ready` waits for the peer's transport parameters ([#8054](https://github.com/moq-dev/moq/pull/8054))

`Session.ready` resolves once the peer's QMux transport parameters arrive, not when the
WebSocket opens. A peer that sends none within `handshakeTimeout` (default 10 s) closes the
session with "handshake timeout".

### Disposition

- Covered by `## Unreleased`: #6644, #6528, #8928, #8295 (corrected above)
- Covered by the Missing notes above: #8296, #8461, #7256, #8054
- No note needed: #9876, #9720, #9686, #9565 (no @moq/qmux API change), #9777 (interop fixes; repeated transport parameters refused), #9041 (behavior: CONNECTION\_CLOSE carries QUIC codes), #8671, #8078, #6906, #6477 (tooling, non-breaking), #8434, #6222 (`@moq/clock` changes; no @moq/qmux surface), #8088 (`streamCredit`/`StreamCredit` added and removed on `main`), #7894 (`streamCredit` added, later removed), #6753 (moq-net drafts)

## rs/moq-auth (moq-auth 0.2.4 -> 0.22)

### Corrections to `## Unreleased`

- "Times and key sets parse strictly, as `@moq/auth` does": misses the other parse refusals added since 0.2.4: explicit `null` ([#9055](https://github.com/moq-dev/moq/pull/9055)), empty base64url fields ([#8707](https://github.com/moq-dev/moq/pull/8707)), `alg`/`kty` mismatches ([#8745](https://github.com/moq-dev/moq/pull/8745)), `jti` and `key_ops` ([#9001](https://github.com/moq-dev/moq/pull/9001)), and `InvalidRoot` when minting ([#7037](https://github.com/moq-dev/moq/pull/7037)). `path::validate` is private. Replace with:
  > ### Tokens, keys, and grants parse strictly, as `@moq/auth` does
  >
  > A token's `exp`, `iat`, and `nbf`, and a grant's `expires`, refuse `null` and anything
  > but whole seconds from 0 to 18446744073: `"exp": null` no longer reads as never
  > expiring, and a negative or later time is refused rather than clamped. Omit a field to
  > leave it unset. An explicit `null` is also refused in a key's `kid`, `scope`, or EC/OKP
  > `d`, and a grant's `root`, `revalidate`, `tier`, or `label` (`"scope": null` loaded as an
  > unrestricted key); delete the field instead.
  >
  > A token's `jti` must be a 1 to 128 character printable-ASCII string; it was read and
  > dropped, and is now `Claims::id`. A `key_ops` listing `encrypt` or `decrypt` is refused,
  > and `KeyOperation::{Encrypt, Decrypt}` are removed.
  >
  > `Jwk::import`, `parse::<Key>()`, and a `KeySet` refuse a JWK whose `alg` or `crv` does not
  > match its `kty`, or one holding an empty base64url field; a set holding one such key fails
  > to load as a whole, so `moq auth serve --key-set` refuses to start. Fix the key's
  > `alg`/`crv`, and give every base64url field a value or drop the key from the set.
  >
  > A `KeySet` refuses two keys sharing a `kid`. A JWK refuses a scope root with an empty
  > segment, such as `/demo`, and `Key::sign` and `Key::with_scope` fail with the new
  > `Error::InvalidRoot` on one. Give each key its own `kid` and spell roots without boundary
  > slashes (`room`, not `/room/`).
- "Shared unsupported CPU error": drop. `Error::UnsupportedCpu` never shipped (0.2.4 had none) and rind 0.4 removed it ([#8432](https://github.com/moq-dev/moq/pull/8432)).
- "Lease async wrappers are opt-in": `lease::Consumer::reported` is new since 0.2.4 ([#7211](https://github.com/moq-dev/moq/pull/7211)). Replace the first sentence with:
  > The lease's `changed`, `closed`, and `revalidate_requested` methods need the `async` Cargo
  > feature, which `client` (a default) and `serve` enable.
- "Mesh endpoints use the signing public key": drop. 0.2.4 had no `mesh` module, and `moq_auth::mesh` was removed ([#8756](https://github.com/moq-dev/moq/pull/8756)).
- "Crypto runs on rind (#7570)": the rind link points at `moq-dev/rind`, and the `UnsupportedCpu` bullet names an error rind 0.4 removed ([#8432](https://github.com/moq-dev/moq/pull/8432)). Replace `[rind](https://github.com/moq-dev/rind)` with `[rind](https://github.com/kixel-ai/rind)`, and drop the bullet "Building a `Key`, or a `Client` given no TLS config, on a CPU that rind refuses fails with the new `Error::UnsupportedCpu`, which names the missing feature."
- "Private RSA JWKs are complete (#6898)": the struct fields went too ([#9919](https://github.com/moq-dev/moq/pull/9919)). Append:
  > `RsaAdditionalPrime` and `RsaPrivateKey::oth` are removed; drop `oth: None` from struct
  > literals.
- "`serve::Refusal` is `serve::Denial` (#6510)": "its variants are unchanged" is wrong against 0.2.4 ([#5996](https://github.com/moq-dev/moq/pull/5996), [#6612](https://github.com/moq-dev/moq/pull/6612), [#7953](https://github.com/moq-dev/moq/pull/7953)). Replace the second sentence with:
  > Rename `serve::Refusal` to `serve::Denial`; `Policy::decide` and `Server::answer` return
  > it. `NoAccess` gains `root: Option<String>`, and `TokenLimit` and `RemoteLimit` become
  > `{ root: Option<String> }`, each the verified token's root. New variants:
  > `MalformedToken(String)` for a token that is not UTF-8 or whose JWT header does not decode,
  > and `Expired { root }` for an expired token, both formerly `InvalidToken`; `MalformedChain`;
  > and `DuplicateJwt`.
- "Typed admission refusals (#5996)": its last sentence names `serve::Refusal` variants, now covered by the `Denial` entry above. Drop "`serve::Refusal::{NoAccess,TokenLimit,RemoteLimit}` now carry an optional verified `root`, and `Expired` carries the verified root."
- "`Grant` reads the ambient clock": misses that every public wall time is now `Wall` ([#6298](https://github.com/moq-dev/moq/pull/6298)) and that the `tokio` feature and `Key::from_file_async` are removed ([#6529](https://github.com/moq-dev/moq/pull/6529), [#8461](https://github.com/moq-dev/moq/pull/8461)). Replace the heading and first paragraph with:
  > ### Times are `kio::clock::Wall`, and `Grant` reads the ambient clock
  >
  > `Claims::{expires, issued, not_before}`, `Grant::expires`, and `Peer::expires` are
  > `kio::clock::Wall` instead of `SystemTime`, and `Claims::with_expires` and `with_issued`
  > take one. Convert with `Wall::try_from(system_time)?`, or read `kio::clock::wall()`.
  >
  > `Grant::deadline` returns a `kio::clock::Instant` instead of a `tokio::time::Instant`.
  > Wait on it with `kio::clock::sleep_until`, which runs on tokio's clock in production.
  >
  > The `tokio` Cargo feature is removed: drop it from `features`. `Key::from_file_async` is
  > removed; call `tokio::fs::read_to_string(path).await?.parse::<Key>()`, or `Key::from_file`
  > from a blocking task.
- "Auth roles are patterns": describes an intermediate `main` state, overturned by [#9251](https://github.com/moq-dev/moq/pull/9251), [#9800](https://github.com/moq-dev/moq/pull/9800), and [#8933](https://github.com/moq-dev/moq/pull/8933): roles are prefixes inside `Access`, and `Access`, `Rate`, and `InvalidRate` exist. `Key::decode` never shipped. Replace with:
  > ### Auth roles are prefixes, with an optional bitrate cap
  >
  > `Claims` hold `publish` and `subscribe`, and `Grant` its `subscribe`, as `Access { path:
  > Prefixes, rate: Option<Rate> }`; `Grant::publish` is a `Publish` holding the same `path`
  > and `rate` plus `exclude_hidden: Prefixes`, beneath which the session publishes no hidden
  > path. `Scope` and `Permissions` hold `Prefixes`. Read a role's paths through
  > `.path`, as in `claims.publish.path.matches(path)`; `Permissions` reads directly, as in
  > `permissions.publish.matches(path)`. `Claims::with_publish` and `with_subscribe` take
  > `Prefix` items, and `Grant::new` and `Permissions::new` take `impl Into<Prefixes>`.
  >
  > moq-auth re-exports `moq_net::{InvalidPrefix, Prefix, Prefixes}` instead of
  > `moq_pattern::{InvalidPattern, Pattern, Patterns, Segment, Specificity}`, and
  > `Error::Pattern` is `Error::Prefix`.
  >
  > Each member is a path prefix covering its subtree: `alice` now covers `alice/cam` too,
  > where 0.2.4 read it as one broadcast. `alice/**` and `**` still parse, as `alice` and the
  > empty prefix `""`, and 0.22 writes prefixes in that form, so 0.2.4 verifiers read the same
  > subtree. A token, key scope, or grant holding any other wildcard (`*/chat`, `cam-*.hang`)
  > is refused; mint it again with prefixes. Legacy `put`/`get` tokens keep their meaning.
  >
  > A role may carry a cap in bits per second, written `{"path": ["alice"], "rate": 8000000}`:
  > build it with `Access::new(prefixes).with_rate(Rate::from_bps(bps)?)` (a grant's publish role
  > with `Publish::new(prefixes).with_rate(...)`) or
  > `Claims::with_publish_rate`/`with_subscribe_rate`. moq-auth 0.2.4 refuses a capped role, so
  > upgrade verifiers before minting one.
  >
  > ```rust
  > // 0.2.4
  > let claims = Claims::default().with_root("room").with_publish([Pattern::subtree("alice")?]);
  > // 0.22
  > let claims = Claims::default().with_root("room").with_publish(["alice".parse()?]);
  > ```
- "Gateway transports and key sets are non-exhaustive (#3943)": 0.2.4's `Iroh` is gone ([#8271](https://github.com/moq-dev/moq/pull/8271)), `Tls` and `Unknown` are new ([#8928](https://github.com/moq-dev/moq/pull/8928)), and `Event`, `Role`, and `Algorithm` also became `#[non_exhaustive]`. Replace the first sentence with:
  > `Transport` gains `Rtmp`, `Srt`, `WebRtc`, `WebTransport`, `Tls`, and `Unknown` (any name
  > this version does not know) and loses `Iroh`; `serve::Keys` gains `Set`. `Transport`,
  > `serve::Keys`, `Event`, `Role`, and `Algorithm` are `#[non_exhaustive]`, so add a wildcard
  > arm. A `tls://` session reports `Tls` instead of `Tcp`.

### Missing notes

#### `Key` and `KeySet` methods are renamed ([#9001](https://github.com/moq-dev/moq/pull/9001), [#9919](https://github.com/moq-dev/moq/pull/9919))

- `Key::to_str` is `to_base64`, and `Key::to_public` is `public`.
- `KeySet::to_str` is `to_json`, `KeySet::to_public_set` is `public`, and `KeySet::find_key`
  is `find`.

The encodings are unchanged.

#### Revalidate cadences under a second are refused ([#9354](https://github.com/moq-dev/moq/pull/9354))

`Grant::validate`, `serve::Server::new`, and `moq auth serve --revalidate` refuse a cadence
below one second, not just zero, with `Error::ShortRevalidate`, which replaces
`Error::ZeroRevalidate`. Raise any sub-second cadence to at least `1s`.

#### Grants name a link, and refuse fields they do not know ([#8933](https://github.com/moq-dev/moq/pull/8933), [#4816](https://github.com/moq-dev/moq/pull/4816))

`Grant::peer: bool` is `Grant::link: Option<Link>`: `Link::Peer` for a cluster peer, and the
new `Link::Upstream` for an upstream peer. The JSON writes `"link": "peer"` or
`"link": "upstream"` beside `"peer": true`, which a relay before 0.22 reads in its place (as a
plain peer, even for an upstream). Keep `"peer": true` beside any `link` until no older relay
runs; a grant naming a link with `peer` false is refused with `Error::InvalidGrant`.

A grant is read only from a JSON object, and a field outside `publish`, `subscribe`, `root`,
`mounts`, `expires`, `revalidate`, `tier`, `label`, `link`, and `peer` refuses the session.
Hidden exclusions nest under the publish role, `{"path": [...], "exclude_hidden": [...]}`,
written only when set, so a grant without them keeps the list a 0.2.x relay reads.
An auth server sends a field newer than the relay only when `Request::relay` (absent before
0.22) names a relay that reads it. A reply the relay cannot read or accept is a final
refusal, not an outage to retry.

#### Requests carry attached credentials ([#7211](https://github.com/moq-dev/moq/pull/7211), [#8923](https://github.com/moq-dev/moq/pull/8923), [#9919](https://github.com/moq-dev/moq/pull/9919))

A relay can attach more tokens to a connection, each re-checked and ended on its own, so
`Event` changes:

- New `Event::Attach { auth }`, where `auth` is the attached credential's id. Its token is in
  `Request::token`; `query` keeps the connection's own.
- `Event::Revalidate` is `Event::Revalidate { auth: Option<String> }`, and `Event::End` gains
  `auth`, both `None` for the connection itself. Build `Event::Revalidate { auth: None }`, and
  match `Event::Revalidate { .. }`. `event.auth()` reads it from any event.

An auth server that refuses an unknown event, as 0.2.4's `serve::Server` does, must be
upgraded before relays that attach. `Client::attach(&connection, token)` drives an attached
credential's lease.

### Auto-trait changes

None.

### Disposition

- Covered by `## Unreleased`: #8221, #8707, #8745, #9055, #7037, #7953, #7607, #7506, #7570, #8432, #10027 (`Client::new(url, None)` stays on rind with the platform verifier, as the rind entry says), #6898, #6778, #5996, #6612, #6298, #5987, #6529, #8461, #7027, #9251, #9800, #5697, #7535, #6448, #3943, #8271, #8928 (all with the corrections above)
- Covered by the Missing notes above: #9001, #9919, #9354, #8933, #4816, #7211, #8923
- No note needed: #9770 (kio's move back into `rs/kio`; no moq-auth surface), #8962 (escaped `/` in roots follows moq-net's path rule, covered by its guide), #8756, #7733, #7984, #8088 (remove or change `mesh`, `UnsupportedCpu`, and peer-grant API that 0.2.4 never had), #6535 (`Policy::mtls_peer` was never published; `mtls_link` is additive), #8205 (`moq auth sign`/`serve` CLI flags live in moq-cli; `Server::with_secret` is new), #8220 (kio `Instant` arithmetic; kio's guide), #8266 (changes `moq_net::auth::Grant`, not moq-auth's), #6648 (moq-auth keeps normalizing its own strings; roots are covered by `InvalidRoot` above), #5731 (`Grant::label` and `Error::InvalidLabel` are additive), #4032 (internal)

## js/auth (@moq/auth 0.2.3 -> 0.22)

### Corrections to `## Unreleased`

- "Times and key sets parse strictly, as `moq-auth` does": misses the key and `jti` refusals since 0.2.3 ([#8745](https://github.com/moq-dev/moq/pull/8745), [#9001](https://github.com/moq-dev/moq/pull/9001), [#7037](https://github.com/moq-dev/moq/pull/7037)). Append:
  > `KeySchema`, `Key.parse`, and `KeySet.parse` refuse a key whose `alg`, `crv`, or EC
  > coordinate length does not match its `kty`, and a `key_ops` listing `encrypt` or
  > `decrypt`. `Key.public` and `KeySet.public` throw for a key that cannot verify. A token's
  > `jti` must be a 1 to 128 character printable-ASCII string. `Key.sign` throws on a root that
  > `Path.from` would refuse.
- "Tiers are metric-safe names (#6778)": `RefusalSchema` is new since 0.2.3 ([#5996](https://github.com/moq-dev/moq/pull/5996)). Replace "`GrantSchema` and `RefusalSchema` refuse" with "`GrantSchema` refuses".
- "Auth roles are patterns": overturned by [#9251](https://github.com/moq-dev/moq/pull/9251), [#9800](https://github.com/moq-dev/moq/pull/9800), and [#8933](https://github.com/moq-dev/moq/pull/8933); `Key.decode` never shipped. Replace with:
  > ### Auth roles are prefixes, with an optional bitrate cap
  >
  > Every role in `Claims`, a key's `Scope`, and a `Grant` is a list of prefixes, each covering
  > its subtree: `alice` now covers `alice/cam` too, where 0.2.3 read it as one broadcast.
  > Verification and `GrantSchema` read `alice/**` and `**` as `alice` and `""` and refuse every
  > other wildcard; `Key.sign` refuses a member holding `*`. Parsed output writes each prefix as
  > `foo/**` or `**`, so answer a relay with `GrantSchema.parse` output rather than a raw object.
  >
  > A `Claims` or `Grant` role is an `Access`: a prefix list, or `{ path, rate }` with a cap in
  > bits per second, which moq-auth 0.2.x refuses. A `Grant`'s `publish` is a `Publish`, whose
  > object form may also name `exclude_hidden` prefixes beneath which the session publishes no
  > hidden path. `Claims.authorize` returns `Prefixes` in each role.
  >
  > The package re-exports `InvalidPrefix`, `Prefix`, and `Prefixes` from `@moq/net/prefix`
  > instead of `@moq/pattern`'s `InvalidPattern`, `Pattern`, `Patterns`, `Segment`,
  > `Specificity`, and `compareSpecificity`. `PatternListSchema` is `PrefixListSchema`, and
  > `patterns(texts)` is removed: call `Prefixes.parse(texts)`.
- "A token must carry its key's `kid` (#3943)": 0.2.3's `TransportSchema` already accepted `rtmp`, `srt`, `webrtc`, and `webtransport`; it now drops `iroh` ([#8271](https://github.com/moq-dev/moq/pull/8271)) and adds `tls` ([#8928](https://github.com/moq-dev/moq/pull/8928)). Replace "The strict transport schema also accepts `rtmp`, `srt`, `webrtc`, and `webtransport`, so an exhaustive `switch` over it needs those arms." with:
  > `TransportSchema` adds `tls`, which a `tls://` session reports instead of `tcp`, and drops
  > `iroh`, which now reads as `unknown`.

### Missing notes

#### Claims use the documented field names ([#9001](https://github.com/moq-dev/moq/pull/9001), [#8368](https://github.com/moq-dev/moq/pull/8368))

- `Claims` fields `exp`, `iat`, and `nbf` are `expires`, `issued`, and `notBefore`, and a
  `jti` is read as `id`. `ClaimsSchema` still parses a raw payload's `exp`/`iat`/`nbf`/`jti`
  into the new names, and `Key.sign` throws on the old names.
- `Key.sign` takes `ClaimsInput`, a `Claims` whose `root` is optional, and refuses `put` and
  `get`; pass `publish` and `subscribe`.
- `authorize(claims, path)` is `Claims.authorize(claims, path)`, and `scopeAllows(scope,
  claims)` is `Scope.allows(scope, claims)`.

#### Grants and requests follow the 0.22 contract ([#8933](https://github.com/moq-dev/moq/pull/8933), [#4816](https://github.com/moq-dev/moq/pull/4816), [#7535](https://github.com/moq-dev/moq/pull/7535), [#7211](https://github.com/moq-dev/moq/pull/7211), [#8923](https://github.com/moq-dev/moq/pull/8923), [#9919](https://github.com/moq-dev/moq/pull/9919))

- `GrantSchema` refuses a field it does not know, and is a pipe, so `GrantSchema.shape` is
  gone; parse with `GrantSchema.parse`.
- A grant marks a cluster link with `link: "peer"` or `link: "upstream"`. `GrantSchema` output
  pairs it with `peer: true`, which a relay before 0.22 reads, and reads `peer: true` alone
  as `link: "peer"`.
- `RequestSchema` adds the `attach` event, whose attached token is in `token` and whose id is
  `auth`; `revalidate` and `end` carry `auth` for an attached credential. Narrow on `event`
  before reading `auth`, and handle `attach` in an exhaustive `switch`.

#### `Key.generate` assigns no `kid`, and the CLI writes base64url keys and expiring tokens ([#9919](https://github.com/moq-dev/moq/pull/9919), [#8205](https://github.com/moq-dev/moq/pull/8205))

- `Key.generate(alg)` no longer assigns a random `kid`. Pass one (`Key.generate(alg, kid)`)
  where a key set selects by `kid`.
- The `moq-auth` bin and its `commander` dependency are removed ([#10695](https://github.com/moq-dev/moq/pull/10695)):
  use `moq auth generate`, `sign`, and `verify` from the `moq` CLI. They write base64url keys
  (every reader auto-detects them), sign an `exp` an hour out by default, and take prefixes
  without wildcards: write `foo/**` as `foo` and `**` as `""`. `moq auth verify` checks no
  connection path: call `Claims.authorize(await Key.verify(key, token), path)` for that.

The package depends on `zod` (`zod/mini`) and `@moq/net` instead of `@zod/mini` and
`@moq/pattern`.

### Disposition

- Covered by `## Unreleased`: #8221, #8745, #7037, #6898, #6778, #9251, #9800, #5697, #6448, #3943, #8271, #8928 (all with the corrections above)
- Covered by the Missing notes above: #9001, #8368, #8933, #4816, #7535, #7211, #8923, #9919, #8205
- No note needed: #8929 (doc comment only), #8962 (escaped `/` follows @moq/net's path rule, covered by its guide), #8671, #8078, #6906, #6477, #5706, #8295 (internal clock, tests, and docs; no `Duration` or `Instant` in @moq/auth's API), #8296 (the `publish_rate` sign shape was replaced by `Access` before any release), #8088 (no @moq/auth surface change), #6612, #5996 (`RefusalSchema` and its `malformed` reason are additive), #5731 (`GrantSchema.label` is additive), #7953 (`PeerSchema.chain` is optional), #4032 (internal)

## rs/moq-crypto (new)

### Disposition

- No note needed: #10027, #8432, #8987, #8947, #8908, #8957, #8961, #8855, #8638, #8366, #8276, #8266, #8088, #8007, #7984, #7959, #7806, #7607, #7678, #7873, #7729, #7752, #7733, #7702 (moq-crypto has never been published, and no published crate's API moved into it: the published moq-e2ee is its own crate again)

## rs/kuic (new)

### Disposition

- No note needed: #10027, #9996 (kuic, formerly the unpublished moq-quic, has never been published; the noq API moq-uring 0.0.26 exposed is covered in moq-uring's guide)

## rs/kongest (new)

### Disposition

- No note needed: #9996 (kongest, formerly the unpublished moq-congestion, has never been published; its factories reached through moq-uring are covered in moq-uring's guide)

## rs/moq-sign (unpublished, now moq-crypto)

### Disposition

- No note needed: #7702, #7597, #7489 (moq-sign was never published, and per-frame signing has left the repository)

## js/sign (@moq/sign, private)

### Disposition

- No note needed: #7702, #7681, #7597, #7489 (private package, never published)

## js/crypto (@moq/crypto, private)

### Disposition

- No note needed: #8947, #8929, #8855, #8638, #8366, #8295, #8296, #8078, #7806, #7846, #7729, #7702 (private package, never published)

## rs/moq-stats (moq-stats 0.2.26 -> 0.22)

### Corrections to `## Unreleased`

- "Async wrappers are opt-in": its second paragraph names `Consumer::{totals, presence, prefix, group}` as awaiting a handshake before; 0.2.26 had only `Consumer::{traffic, sessions}`, and `Consumer::group` was added and removed on `main` ([#6428](https://github.com/moq-dev/moq/pull/6428), [#8340](https://github.com/moq-dev/moq/pull/8340)). Replace the entry with:
  > Enable the `async` Cargo feature to await the readers' `next` and `Publisher::run`:
  > `moq-stats = { version = "...", features = ["async"] }`, also with
  > `default-features = false`. Without it, drive `poll_next` and `Publisher::poll_run`.
  >
  > `consume::Consumer::{totals, presence, prefix}` return their reader at once instead of
  > awaiting the subscription handshake, as `traffic` and `sessions` did: drop the `.await`.
  > The handshake finishes on the reader's first `next`, which fails with its error.
- "Group counters have their own epoch type": drop. `GroupFrame` never shipped; [#8340](https://github.com/moq-dev/moq/pull/8340) renamed it `BucketFrame`, whose `epoch: Epoch` is covered by "The stats broadcast is one per node, with totals, presence, prefix, and bucket tracks" below.
- "`moq_net::Path` has no lifetime": add that `produce::Config::prefix` is a `moq_net::Prefix`, not a `Path` ([#9919](https://github.com/moq-dev/moq/pull/9919)). Replace with:
  > Functions that took `impl AsPath` take `impl Into<Path>`, so pass a `Path` rather than a
  > string, and fields and returns that were `PathOwned` are `moq_net::Path`, except
  > `produce::Config::prefix`, which is a `moq_net::Prefix` (below). See moq-net's migration
  > for the rest.
- "`Refusal` is `RefusalKind` (#6510)": drop. moq-stats 0.2.26 never re-exported `Refusal`; it re-exported `Handle`, `Presence`, `Registry`, `Role`, `Tier`, and `Traffic`, and those re-exports are gone (see "moq-stats re-exports nothing from `moq_net::stats`" below).
- "One compressed track per stats name": describes renaming `totals_track`, `presence_track`, `prefix_track`, `consume::Traffic`, and `consume::Sessions`, an intermediate shape: 0.2.26 had `traffic_track` and `sessions_track`, and `consume::Config` is now removed ([#9919](https://github.com/moq-dev/moq/pull/9919)). Drop it; "The stats broadcast is one per node, with totals, presence, prefix, and bucket tracks" below states the net change.
- "A returning group restarts under a new instance (#4904)": drop. Groups (now buckets) are no longer broadcasts ([#6428](https://github.com/moq-dev/moq/pull/6428)); the net behavior (a returning bucket is a new track with a new epoch; each announcement of the node broadcast has a fresh identity) is in the note below.

### Missing notes

#### The stats broadcast is one per node, with totals, presence, prefix, and bucket tracks ([#6428](https://github.com/moq-dev/moq/pull/6428), [#7046](https://github.com/moq-dev/moq/pull/7046), [#5731](https://github.com/moq-dev/moq/pull/5731), [#8340](https://github.com/moq-dev/moq/pull/8340), [#7769](https://github.com/moq-dev/moq/pull/7769), [#9919](https://github.com/moq-dev/moq/pull/9919))

The stats wire layout and the readers that follow it are replaced. The full contract is at
<https://doc.moq.dev/concept/stats>.

Wire:

- Each node publishes one broadcast, `<prefix>/node/<node>`, at any `depth`. Depth groups no
  longer announce their own `<prefix>/<group>/node/<node>` broadcasts: each bucket of leading
  path segments is a track on the node's broadcast, `[<bucket>/]bucket.<epoch>.json`, found
  through the broadcast's track listing. A bucket returning after its `linger` is a new track
  with a new `epoch`, counted from zero. Each announcement of the node broadcast carries a fresh
  identity, so a restarted node is a new broadcast at the same path.
- The per-tier `[<tier>/]publisher.json`, `[<tier>/]subscriber.json`, and
  `[<tier>/]sessions.json` tracks are gone. `totals.json` carries each tier's totals keyed by
  tier label (`""` for the default tier); `<label>/presence.json` and `<path>/prefix.json` are
  served on request.
- Sessions are keyed by the grant's stats label, not the auth root.
- The `.json.z` siblings are gone: every stats track is one track carrying compressed
  `moq_json::snapshot` groups, and moq-net hands readers plain frames.
- Traffic and presence JSON drop the old duplicate spellings (`announced`,
  `announced_closed`, `broadcasts`, `broadcasts_closed`, `subscriptions`,
  `subscriptions_closed`, `sessions`, `sessions_closed`); read `announces_*`, `broadcasts_*`,
  `subscriptions_*`, and `sessions_*` (`_started` / `_ended`), which 0.2.26 also wrote
  ([#8922](https://github.com/moq-dev/moq/pull/8922)).

Rust API:

- Removed: `traffic_track`, `sessions_track`, `COMPRESSED_SUFFIX`, `NodePath`, `TrafficFrame`,
  `SessionsFrame`, `consume::Config`, `Consumer::{traffic, sessions}`,
  `consume::{Traffic, Sessions}`, `aggregate::Consumer::{traffic, sessions}`,
  `aggregate::{TrafficConsumer, SessionsConsumer}`, and
  `aggregate::Config::{depth, with_depth, compression, with_compression}`.
- New readers: `consume::Consumer::{totals, presence, prefix}` and
  `aggregate::Consumer::{totals, bucket, presence, prefix}`, yielding `TotalsFrame`,
  `PresenceFrame`, `PrefixFrame`, and (for `bucket`) each tier's `Bucket`. Track names:
  `TOTALS_TRACK` (a `&'static str`), `presence_track(label)`, `prefix_track(path)`,
  `bucket_track(bucket, &epoch)`, and `parse_bucket_track(name)`.
- `consume::Consumer::new(broadcast)` takes no config.
- `parse_node_path(prefix, path)` drops `depth` and returns the node as `Option<Path>`.
- `aggregate::Config` gains `grace` (`with_grace`, default 10 minutes), how long a departed
  node's traffic waits to return.

```rust
// 0.2.26
let consumer = moq_stats::Consumer::new(broadcast, moq_stats::consume::Config::new());
let mut traffic = consumer.traffic(&Tier::default(), Role::Publisher).await?;
while let Some(frame) = traffic.next().await? {
	for (path, egress) in frame { /* ... */ }
}

// 0.22, with features = ["async"]
let consumer = moq_stats::Consumer::new(broadcast);
let mut totals = consumer.totals()?;
while let Some(frame) = totals.next().await? {
	let egress = frame.get("").map(|tier| tier.publisher); // default tier
}

// Per-path traffic: read a bucket across every node.
let stats = moq_stats::aggregate::Consumer::new(origin, moq_stats::aggregate::Config::new())?;
let mut bucket = stats.bucket(moq_net::Path::empty());
while let Some(tiers) = bucket.next().await? {
	if let Some(tier) = tiers.get("") {
		for (path, usage) in &tier.paths { /* usage.publisher, usage.subscriber */ }
	}
}
```

#### `Producer::new` returns a `Publisher` to run, and validates its config ([#7360](https://github.com/moq-dev/moq/pull/7360), [#9874](https://github.com/moq-dev/moq/pull/9874), [#9919](https://github.com/moq-dev/moq/pull/9919), [#9800](https://github.com/moq-dev/moq/pull/9800))

`Producer::new(config)` no longer spawns the publish task. It returns
`moq_stats::Result<(Producer, Publisher)>`; spawn `publisher.run()` (with the `async` feature)
or drive `publisher.poll_run(waiter)` on your runtime. It fails with `Error::ZeroInterval` for a
zero `interval` and `Error::InvalidPrefix` for a prefix that is not a valid broadcast path,
instead of panicking. `aggregate::Consumer::new(origin, config)` likewise returns
`moq_stats::Result<Consumer>`, failing with `Error::ZeroGrace` for a zero `grace`.

`produce::Config::prefix` is a `moq_net::Prefix`, and `with_prefix` takes one, so a prefix
holding `*` is refused when parsed, and an empty one fails `Producer::new` with
`Error::EmptyPrefix`. `produce::Config::node` is an `Option<moq_net::Path>`.
`produce::Config::new(origin)` takes the origin it publishes into; `with_origin` and `Default` are
removed. Use `Producer::disabled()` for a producer that publishes nothing, such as when stats are off.

```rust
let config = moq_stats::produce::Config::new(origin)
	.with_prefix(".stats".parse()?);
let (producer, publisher) = moq_stats::Producer::new(config)?;
tokio::spawn(publisher.run());
```

#### moq-stats re-exports nothing from `moq_net::stats` ([#8298](https://github.com/moq-dev/moq/pull/8298), [#8247](https://github.com/moq-dev/moq/pull/8247))

`moq_stats::{Handle, Presence, Registry, Role, Tier, Traffic}` are gone. Import them from
`moq_net::stats`, adding `moq-net` as a dependency if you relied on moq-stats alone.

### Disposition

- Covered by `## Unreleased`: #7607 (async feature, corrected above), #6843 (`Path` lifetime, corrected above)
- Covered by the Missing notes above: #6428, #7046, #5731, #8340, #7769, #9919, #7360, #9874, #9800, #8298, #8247, #4904 (folded into the per-node broadcast note: a returning bucket is a new epoch, each announcement a fresh identity)
- No note needed: #9967, #9848, #9770, #9720, #9550, #9490, #9409, #9362, #9386, #9196, #9130, #9150, #9054, #8938, #8908, #8910, #8962, #8961, #8638, #8375, #8220, #8369, #8276, #8292, #8063, #8023, #7806, #7678, #7736, #7729, #7752, #7489, #7027, #7475, #7036, #6994, #7037, #7172, #6445, #6648, #6752, #6744, #6464, #6138, #6470, #6298, #6054, #6020, #5677, #5930, #5732, #5560, #5083, #5087, #4916, #4708, 8c62e88b27, #4384, #4032 (moq-stats changed only as a caller of moq-net, moq-json, or kio; moq-net, moq-json, and kio types reached through moq-stats are covered by their own guides), #9041 (behavior: the producer aborts on any encoder error), #9384 (additive `produce::Config::roots`, `root_prefix`; wire adds a `<prefix>/root/...` sibling category readers already skip), #9398, #9328 (additive presence fields), #8266 (`membership` refusal field new since release), #8392 (feature-gated test support only), #8088 (no moq-stats surface change), #5681 (internal timing)

## js/stats (@moq/stats, private)

Never published: [#10683](https://github.com/moq-dev/moq/pull/10683) makes it a private package.

### Disposition

- No note needed: #9800, #9467, #9398, #9328, #9150, #9151, #8938, #8908, #8962, #8638 (@moq/stats is new and unpublished)
- Covered by the rs/moq-stats Missing notes: #8922 (the stats JSON loses its duplicate field spellings, a wire change for any reader of published moq-stats output)

## Decisions

Decided 2026-12-01 (maintainer, /quest-run); the [delta pass](/quest/m3/release/migrate-audit.md) records each.

- `moq_tokio::Connection` and `mdns::Discovery` unwind-safety losses are documented, not restored, with the note above.
- Agent: notes for `quic::driver` and `quic::web`, which 0.19.38 never exported and which are public only under `test-support`, are dropped under the net-change rule.

## Notes for the cut

- \#9919 is listed as open in BRIEF.md but is merged on HEAD (db606a503e); its moq-auth, @moq/auth, and moq-stats changes are covered above.
- kuic-sock: [#10066](https://github.com/moq-dev/moq/pull/10066) renamed moq-sock in place, so its section is kuic-sock's, against the moq-sock 0.2.0 baseline, and its guide is `rs/kuic-sock/MIGRATE.md`. `just api-diff` finds no kuic-sock baseline, so compare it against moq-sock 0.2.0 by hand.
- Since this audit, `release` published kio 0.7.0 (2026-11-30) with its own `0.6 -> 0.7` `MIGRATE.md` section, and npm got `@moq/qmux` 0.3.6 from web-transport (2026-11-22). Recheck the `rs/kio` section against what 0.7.0 shipped, recording only what changed since, and the `js/qmux` section against 0.3.6 (or the last version web-transport publishes before its freeze).
- kio-macros 0.1.0 is published and its source is identical to HEAD's `rs/kio/macros`, so it needs no section; it moves to 0.7.x only to share the `kio` group's minor (`version.json`), a version jump with no API change.
- Candidate versions follow BREAKING.md section 4 (`0.22` shared-minor, `0.7` kio, `0.8` qmux, `0.4` @moq/qmux). moq-auth (0.2.4), @moq/auth (0.2.3), and moq-stats (0.2.26) are assumed to join `0.22`; kuic-sock is exempt and first publishes at `0.1.0`; check at the cut.
- [#9996](https://github.com/moq-dev/moq/pull/9996): any surviving entry that says `moq-quic`/`moq_quic` or `moq-congestion` must say `kuic` or `kongest`. The corrections above already do.
- CLI changes found here belong in moq-cli's guide, not these: `moq auth verify` prints JSON ([#9919](https://github.com/moq-dev/moq/pull/9919)), `moq auth sign` writes an hour's `exp` by default, and `moq auth serve --listen-public` needs `--listen-secret` ([#8205](https://github.com/moq-dev/moq/pull/8205)); `--connect-once` and the `--quic-keep-alive` and `loss`/`delay` spellings ([#6529](https://github.com/moq-dev/moq/pull/6529), [#9876](https://github.com/moq-dev/moq/pull/9876), [#8944](https://github.com/moq-dev/moq/pull/8944)).
- Rollout order belongs in moq-relay's guide: auth servers upgrade before relays, since 0.2.4's `moq auth serve` refuses the `attach` event and reads `"tls"` as unknown ([#7211](https://github.com/moq-dev/moq/pull/7211), [#8928](https://github.com/moq-dev/moq/pull/8928)), and grants keep `"peer": true` beside `link` until no pre-0.22 relay runs ([#8933](https://github.com/moq-dev/moq/pull/8933)).
- Security-relevant net change, stated in the moq-auth and @moq/auth role notes: a bare token member such as `alice` read as one broadcast in 0.2.x and covers its subtree in 0.22 ([#9251](https://github.com/moq-dev/moq/pull/9251)).
- API shape worth a look, not a migration issue: `moq_stats::produce::Config::prefix` is a `moq_net::Prefix`, while `aggregate::Config`'s prefix is a `Path`.
