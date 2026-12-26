# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-tokio-v0.22.6...moq-tokio-v0.22.7) - 2026-12-26

### Added

- *(ffi)* log native errors until the app picks a level ([#14255](https://github.com/moq-dev/moq/pull/14255))
- *(kixel-net,moq-net,moq-relay)* push tracks to one listener over kixel links ([#14095](https://github.com/moq-dev/moq/pull/14095))
- *(kixel-net)* forward 1:1 datagram flows across links and relays ([#14069](https://github.com/moq-dev/moq/pull/14069))
- *(tokio)* move a client's live QUIC sessions to a new address ([#14005](https://github.com/moq-dev/moq/pull/14005))
- *(cli)* structured play metrics, mono audio files, and audio kind for raw imports ([#13975](https://github.com/moq-dev/moq/pull/13975))
- *(net)* retry a first connect closed with TOO_MANY_REQUESTS ([#13910](https://github.com/moq-dev/moq/pull/13910))
- *(kuic,net)* give up stream and datagram data that would arrive past its deadline ([#13507](https://github.com/moq-dev/moq/pull/13507))
- *(moq-uring)* one UDP port for QUIC, WebRTC, and SRT on io_uring ([#13565](https://github.com/moq-dev/moq/pull/13565))
- *(tokio)* key the cluster listener's stateless resets by role ([#13243](https://github.com/moq-dev/moq/pull/13243))
- *(moq-lite)* omit frame sizes from lite-08 metadata ([#12414](https://github.com/moq-dev/moq/pull/12414))
- *(auth)* grant 1:1 tunnel dial and accept rights ([#12842](https://github.com/moq-dev/moq/pull/12842))
- *(relay)* warn on expired TLS certificates and expose cert metrics ([#13092](https://github.com/moq-dev/moq/pull/13092))
- *(cli)* group help, explain startup failures and reuse relay certificate pairs ([#13105](https://github.com/moq-dev/moq/pull/13105))
- *(srt)* serve SRT on the QUIC port's demux, and abort silent ingests ([#13042](https://github.com/moq-dev/moq/pull/13042))
- *(net,tokio)* report failed addresses when a connect times out ([#12997](https://github.com/moq-dev/moq/pull/12997))
- *(relay)* serve QUIC from one worker per core by default on Linux ([#12880](https://github.com/moq-dev/moq/pull/12880))
- *(quic)* send Retry under load on public listeners ([#12830](https://github.com/moq-dev/moq/pull/12830))
- *(publish)* adapt bitrate from viewer echo reports ([#12741](https://github.com/moq-dev/moq/pull/12741))
- *(webrtc)* serve WHIP and WHEP on a QUIC listener's shared port ([#12710](https://github.com/moq-dev/moq/pull/12710))
- *(qmux)* pace live session grants over TCP, TLS and WebSocket ([#12717](https://github.com/moq-dev/moq/pull/12717))

### Fixed

- *(relay)* cap an IPv6 /48's share of handshakes and /announced reads ([#14235](https://github.com/moq-dev/moq/pull/14235))
- *(relay)* bound unfinished TCP handshakes and /announced reads per source ([#14190](https://github.com/moq-dev/moq/pull/14190))
- *(tokio,relay,uring)* reject URL smuggling through Host and CONNECT ([#14182](https://github.com/moq-dev/moq/pull/14182))
- bound cap marks, buffered video memory, and remembered WebSocket wins ([#14130](https://github.com/moq-dev/moq/pull/14130))
- *(tokio)* keep a startup pause from failing the mDNS advertise gate ([#14173](https://github.com/moq-dev/moq/pull/14173))
- *(uring)* report a reset or malformed CONNECT stream as an error ([#14166](https://github.com/moq-dev/moq/pull/14166))
- *(tokio)* keep the clock example's subscriber running across minutes ([#14041](https://github.com/moq-dev/moq/pull/14041))
- *(kuic)* reset a client whose handshake a restarted server never confirmed ([#13981](https://github.com/moq-dev/moq/pull/13981))
- *(relay)* dial a LAN peer as its latest advertisement says ([#13739](https://github.com/moq-dev/moq/pull/13739))
- *(tokio)* report at most 256 LAN peers without a secret ([#13737](https://github.com/moq-dev/moq/pull/13737))
- *(net)* drain the HTTP/3 critical streams instead of pausing them ([#13696](https://github.com/moq-dev/moq/pull/13696))
- *(net)* keep transport::web::Recv compatible with published 0.22.5 implementors ([#13676](https://github.com/moq-dev/moq/pull/13676))
- *(kuic)* evict only paused streams over unread data, and drain paced streams ([#13479](https://github.com/moq-dev/moq/pull/13479))
- *(relay,tokio)* require verified TLS schemes for LAN peers and pin localhost ([#13411](https://github.com/moq-dev/moq/pull/13411))
- revert unreleased 0.22 audit APIs and internalize cluster reset key ([#13279](https://github.com/moq-dev/moq/pull/13279))
- *(kuic)* charge the send window for the memory it holds ([#13330](https://github.com/moq-dev/moq/pull/13330))
- *(kuic)* hold a stream slot until all its state is gone ([#13355](https://github.com/moq-dev/moq/pull/13355))
- *(tokio)* escape terminal control characters in log fields ([#13349](https://github.com/moq-dev/moq/pull/13349))
- *(net,tokio,uring)* bound WebTransport stream sorting and end a session the peer closed ([#13203](https://github.com/moq-dev/moq/pull/13203))
- *(kuic)* derive staleness from our own idle timeout ([#13340](https://github.com/moq-dev/moq/pull/13340))
- *(rtsp)* keep retina from acting on or logging server-supplied URLs ([#13314](https://github.com/moq-dev/moq/pull/13314))
- *(tokio,auth,relay)* bound the fingerprint fetch and pin localhost ([#13315](https://github.com/moq-dev/moq/pull/13315))
- *(kuic)* free a closed connection's buffers and bound its closing period ([#13299](https://github.com/moq-dev/moq/pull/13299))
- *(tokio)* settle a session on every complete WebTransport capsule ([#13252](https://github.com/moq-dev/moq/pull/13252))
- *(net,js)* keep readers when a connection leaves its session ([#12999](https://github.com/moq-dev/moq/pull/12999))
- *(kuic)* make connection phases move only forward ([#13206](https://github.com/moq-dev/moq/pull/13206))
- *(auth)* judge a client certificate chain once, at the handshake ([#13205](https://github.com/moq-dev/moq/pull/13205))
- *(tokio)* write each log event as exactly one line ([#13190](https://github.com/moq-dev/moq/pull/13190))
- *(ci)* repair the Nightly lint, capture, Windows and TSan media jobs ([#13156](https://github.com/moq-dev/moq/pull/13156))
- *(kuic)* detect one-way cuts within three probe intervals ([#12832](https://github.com/moq-dev/moq/pull/12832))
- *(tokio)* keep log lines after a refused level check, and name the failing RTSP session ([#12896](https://github.com/moq-dev/moq/pull/12896))
- *(relay)* print one error prefix, log the internal listener, and correct stale docs ([#13036](https://github.com/moq-dev/moq/pull/13036))
- *(test)* stop the untrusted-cert TLS test stalling on a held IPv6 port ([#12837](https://github.com/moq-dev/moq/pull/12837))
- *(kuic)* pace split Initial flights through handshake retries ([#12715](https://github.com/moq-dev/moq/pull/12715))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(cli,bench)* split the CLI guide per verb and the bench README per suite ([#14163](https://github.com/moq-dev/moq/pull/14163))
- *(kongest)* correct how fast KBR follows a lossless capacity drop ([#14148](https://github.com/moq-dev/moq/pull/14148))
- *(net)* run the relay flight's JavaScript relay on host time ([#14028](https://github.com/moq-dev/moq/pull/14028))
- *(deps)* drop wiremock, tower-http 0.7, and the direct chrono dev-dependency ([#14013](https://github.com/moq-dev/moq/pull/14013))
- speed up the stale-copy and handover model searches ([#13935](https://github.com/moq-dev/moq/pull/13935))
- *(transport)* run one contract over every transport backend ([#13921](https://github.com/moq-dev/moq/pull/13921))
- *(tokio)* cover the WebSocket to QUIC upgrade on a manual clock ([#13860](https://github.com/moq-dev/moq/pull/13860))
- *(net,tokio,relay)* gate the unreleased kixel APIs behind _kixel ([#13766](https://github.com/moq-dev/moq/pull/13766))
- *(kuic,net)* hold stream and datagram deadlines for a later cut ([#13759](https://github.com/moq-dev/moq/pull/13759))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- Run hop-by-hop MoQ as a kixel-00-wip service on opt-in 0.22.x relays ([#13471](https://github.com/moq-dev/moq/pull/13471))
- Add native Service::Stream unicast forwarding to kixel-net and opt-in moq-relay ([#13303](https://github.com/moq-dev/moq/pull/13303))
- *(tokio)* move fresh_port and dialer tests onto the simulated network ([#13415](https://github.com/moq-dev/moq/pull/13415))
- Revert unreleased echo bitrate adaptation and deprecate 0.22 .echo APIs ([#13222](https://github.com/moq-dev/moq/pull/13222))
- Random fault schedules run against a simulated relay cluster ([#12829](https://github.com/moq-dev/moq/pull/12829))
- correct raw track, announce, and route guidance in the SDK guides ([#13040](https://github.com/moq-dev/moq/pull/13040))
- stop three flakes that race a port or a retransmitted dial ([#12994](https://github.com/moq-dev/moq/pull/12994))
- *(net,tokio)* cut per-group Drops/Ledger/Delivered churn and WebTransport uni-header boxing ([#12802](https://github.com/moq-dev/moq/pull/12802))
- Prepare Phase 1 moq crates for wasm32-wasip1 ([#12760](https://github.com/moq-dev/moq/pull/12760))
- Add device-independent headless Y4M/WAV I/O and listener bandwidth adaptation to moq CLI ([#12736](https://github.com/moq-dev/moq/pull/12736))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- Address validation and bounded per-source admission on the cluster QUIC listener ([#12687](https://github.com/moq-dev/moq/pull/12687))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

### Added

- `Client::rebind` moves a client's live QUIC sessions, and its later dials, to a new local address without a redial. Call it when the device changes networks.
- `connection::Monitor::peer_implementation` is the implementation the serving session's peer named in its SETUP, if any.
- `Client::link` reaches a server for a [`kixel_net::link`](https://docs.rs/kixel-net) (experimental `kixel-00-wip`), and `server::Config::link` takes them beside MoQ sessions, handed out by `Listener::accept_peer`, on QUIC, WebTransport, TCP, TLS, Unix sockets, and WebSocket. `Listener::accept` still returns MoQ sessions only, and turns links away. All of it needs the private `_kixel` feature and is exempt from semver: any release may change it.
- `Client::with_link` runs a client's MoQ sessions over a link to every peer that takes one, beside the `link::Tunnels` its `link::Services` name. Any other peer gets the session alone.
- `connection::Monitor::synced` resolves once a session serves and its peer has announced all it had at first, so whatever that connection replaces may go.
- `quic::demux::WebRtc::local_addr` reports the shared port's address, so a WebRTC stack fed from it can advertise that port.
- `server::Request::qmux_pacer` returns live send and receive limits for QMux sessions.
- `server::Request::with_allocator` hands an accepted session the allocator its publishers reserve on.
- Congestion control per connection: `server::Request::with_congestion` switches an accepted QUIC connection's controller before SETUP is answered, `Client::with_congestion` picks the controller every QUIC dial of that client starts on, and `quic::CongestionControl::custom` builds an application's own controller from a closure, which can capture per-session state.
- A QUIC session offers moq-net a probe target according to the controller running it when the session starts, not the one its handshake started with.

- `Connecting::drain` and `Connecting::hold`, so a connection still on its first dial drains as `Connection::drain` does: a session published before the drain gets a GOAWAY, and a dial still running stops.
- `server::Request::link`, the session's `server::Link`.
- `server::Request::without_publisher` and `without_subscriber` clear an origin the server config set, as `moq_net::server::Handshake` does.

- `tls::Listen::resolver` is consulted first on every handshake, and when it returns `None` the certificates from `cert`/`key`, `generate`, and `identity` answer by SNI as usual, so an embedder that obtains some certificates itself, such as from an ACME CA, keeps a file or generated fallback. A resolver alone is enough; fingerprints cover only the loaded certificates.

- `tls::Listen::configured` is public, so a listener given a shared `tls::Serve` can refuse other `listen.tls` settings.

- `Connection::peer_identity`, the server certificate chain the live session's TLS dial (QUIC, WebTransport, `tls://`, or `wss://`) verified against `tls::Connect`'s trust, tracing `lineage()` to the custom root it verified against. `None` off TLS, with `insecure`, and for an `http://` dial that pinned a fingerprint fetched over plaintext. `tls::Connect::peer` builds the same identity for a dialer outside MoQ.
- `Error::ConnectTimeoutFailures`, a connect timeout naming each address or transport that had already failed (`failover::Failure`), such as a rejected certificate on IPv4 while IPv6 never answers. It retries like `Error::ConnectTimeout`, which now means nothing had failed yet.

### Changed

- A first connect the peer closes for lack of capacity (`TOO_MANY_REQUESTS`) retries under `Backoff` until it is admitted, instead of failing at once.
- A WebTransport client that offers several protocols gets the server's most preferred one, as raw QUIC and WebSocket clients do, rather than the first of its own list the server knows.
- WebSocket dials race the host's addresses and report each one that failed, as QUIC and TCP dials do. `connect.race` and `connect.resolution_delay` now apply to them.
- Dedicated `tls://` listeners now report the negotiated ALPN in `Request::link().alpn`. Plain `tcp://` still reports `None`.
- `Client::close` closes every QUIC endpoint when called, and the returned future only waits for the closes to go out, so the client's close stands over the cancel of a session dropped just before it.
- `tls::Listen::server_config` builds through `load()`, so its certificate files reload in place like the QUIC listener's, each call starts a reload watcher that can fail with `Error::Watch`, and client roots always disable session resumption.
- A listener with no loaded certificate logs a handshake its resolver declines at debug instead of warning.
- `connect::Target`'s `Debug` omits userinfo, queries, and paths from dial URLs except for Unix socket paths, which identify the socket.
- The `jemalloc` feature uses tikv-jemallocator 0.8. A binary that depends on `tikv-jemallocator` itself must move to 0.8 too, since both majors link `jemalloc`; or install `moq_tokio::jemalloc::Allocator` instead.

### Deprecated

- `server::Request::remote_addr`, `local_addr`, `server_name`, and `alpn`: read `link().remote`, `link().local`, `link().server_name`, and `link().alpn` instead.
- `Client::new` and `Server::new`; build them with `client::Config::init` and `server::Config::init`.
- `tls::Serve::resolver` and `tls::Error::ConflictingResolver`: set `tls::Listen::resolver` and call `load()` instead, which layers the resolver over any other certificate source rather than refusing them.

### Fixed

- `Log` no longer drops a log line when `RUST_LOG` raises one target above the default level. A `log`-crate dependency asking whether debug was on, as the RTSP client does for each packet, could cost the thread its next line.
- `Log` writes each event to stderr as exactly one line. A `\n` or `\r` in a message, field, or span field, such as a peer's broadcast path or reason phrase, is now escaped instead of starting a forged log line.
- `mdns::Config::advertise` no longer fails because the process was paused for 5 seconds during startup, as by `SIGSTOP`, a VM pause, or a suspend. A pause now costs at most half a second of the wait.

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-tokio-v0.22.5...moq-tokio-v0.22.6) - 2026-12-24

### Fixed

- fixup! fix(kuic): evict only paused streams over unread data, and drain paced streams (backport #13479)
- *(kuic)* evict only paused streams over unread data, and drain paced streams (backport #13479)

### Other

- Merge remote-tracking branch 'origin/release' into t3/backport-release-fixes

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-tokio-v0.22.4...moq-tokio-v0.22.5) - 2026-12-24

### Fixed

- fixup! fix(quic): bound a public listener's handshakes, with a Retry past the bound (backport #12830)
- *(net,tokio,uring)* bound WebTransport stream sorting and end a session the peer closed (backport #13203)
- *(kuic)* make connection phases move only forward (backport #13206)
- *(auth)* judge a client certificate chain once, at the handshake (backport #13205)
- *(quic)* bound a public listener's handshakes, with a Retry past the bound (backport #12830)
- *(tokio)* settle a session on every complete WebTransport capsule (backport #13252)

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-tokio-v0.22.3...moq-tokio-v0.22.4) - 2026-12-20

### Added

- Congestion control per connection: `server::Request::with_congestion` switches an accepted QUIC connection's controller before SETUP is answered, `Client::with_congestion` picks the controller every QUIC dial of that client starts on, and `quic::CongestionControl::custom` builds an application's own controller from a closure, which can capture per-session state.
- A QUIC session offers moq-net a probe target according to the controller running it when the session starts, not the one its handshake started with.

- `Connecting::drain` and `Connecting::hold`, so a connection still on its first dial drains as `Connection::drain` does: a session published before the drain gets a GOAWAY, and a dial still running stops.
- `server::Request::link`, the session's `server::Link`.
- `server::Request::without_publisher` and `without_subscriber` clear an origin the server config set, as `moq_net::server::Handshake` does.

- `tls::Listen::resolver` is consulted first on every handshake, and when it returns `None` the certificates from `cert`/`key`, `generate`, and `identity` answer by SNI as usual, so an embedder that obtains some certificates itself, such as from an ACME CA, keeps a file or generated fallback. A resolver alone is enough; fingerprints cover only the loaded certificates.

- `tls::Listen::configured` is public, so a listener given a shared `tls::Serve` can refuse other `listen.tls` settings.

- `Connection::peer_identity`, the server certificate chain the live session's TLS dial (QUIC, WebTransport, `tls://`, or `wss://`) verified against `tls::Connect`'s trust, tracing `lineage()` to the custom root it verified against. `None` off TLS, with `insecure`, and for an `http://` dial that pinned a fingerprint fetched over plaintext. `tls::Connect::peer` builds the same identity for a dialer outside MoQ.

### Changed

- Dedicated `tls://` listeners now report the negotiated ALPN in `Request::link().alpn`. Plain `tcp://` still reports `None`.
- `Client::close` closes every QUIC endpoint when called, and the returned future only waits for the closes to go out, so the client's close stands over the cancel of a session dropped just before it.
- `tls::Listen::server_config` builds through `load()`, so its certificate files reload in place like the QUIC listener's, each call starts a reload watcher that can fail with `Error::Watch`, and client roots always disable session resumption.
- A listener with no loaded certificate logs a handshake its resolver declines at debug instead of warning.
- `connect::Target`'s `Debug` omits userinfo, queries, and paths from dial URLs except for Unix socket paths, which identify the socket.
- The `jemalloc` feature uses tikv-jemallocator 0.8. A binary that depends on `tikv-jemallocator` itself must move to 0.8 too, since both majors link `jemalloc`; or install `moq_tokio::jemalloc::Allocator` instead.

### Deprecated

- `server::Request::remote_addr`, `local_addr`, `server_name`, and `alpn`: read `link().remote`, `link().local`, `link().server_name`, and `link().alpn` instead.
- `Client::new` and `Server::new`; build them with `client::Config::init` and `server::Config::init`.
- `tls::Serve::resolver` and `tls::Error::ConflictingResolver`: set `tls::Listen::resolver` and call `load()` instead, which layers the resolver over any other certificate source rather than refusing them.

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-tokio-v0.22.2...moq-tokio-v0.22.3) - 2026-12-13

### Other

- updated the following local packages: moq-net, kuic, qmux

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-tokio-v0.22.1...moq-tokio-v0.22.2) - 2026-12-11

### Fixed

- *(net,tokio)* sample an idle session only while its send estimate is read ([#10122](https://github.com/moq-dev/moq/pull/10122))

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-tokio-v0.22.0...moq-tokio-v0.22.1) - 2026-12-08

### Other

- head the shipped 0.22.0 changelog entries under their versions

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.38...moq-tokio-v0.22.0) - 2026-12-06

### Added

- `server::Request::with_quic_limits` sets the QUIC limits `ok` applies before answering SETUP. A server QUIC connection holds only `moq_net::transport::SETUP_RECEIVE_WINDOW` until `ok` opens `[quic] receive_window`, so a client cannot bank credit before it is admitted.

- `server::Request::poll_expired` and `expired` resolve once the handshake deadline passes, having closed the session with the timeout code, so a caller races admission against them.

## [0.19.38](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.37...moq-tokio-v0.19.38) - 2026-11-23

### Fixed

- *(moq-net)* bounce a route renamed in place, and say a front serves one source

## [0.19.37](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.36...moq-tokio-v0.19.37) - 2026-11-15

### Other

- update Cargo.toml dependencies

## [0.19.36](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.35...moq-tokio-v0.19.36) - 2026-11-11

### Fixed

- *(net)* GOAWAY local check decodes every IPv4 spelling (backport)

## [0.19.35](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.34...moq-tokio-v0.19.35) - 2026-11-08

### Other

- updated the following local packages: moq-net

## [0.19.34](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.33...moq-tokio-v0.19.34) - 2026-11-05

### Other

- updated the following local packages: moq-net

## [0.19.33](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.32...moq-tokio-v0.19.33) - 2026-11-03

### Other

- update Cargo.toml dependencies

## [0.19.32](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.31...moq-tokio-v0.19.32) - 2026-11-03

### Fixed

- *(tokio)* refuse SETUP paths on URI bindings and keep iroh keys private on release

### Other

- format the release backport

## [0.19.31](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.30...moq-tokio-v0.19.31) - 2026-10-30

### Fixed

- *(relay)* keep cluster peers on a draining relay until it closes (backport #6423)

## [0.19.30](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.29...moq-tokio-v0.19.30) - 2026-10-28

### Fixed

- *(moq-tokio)* grant qmux sessions the QUIC stream limit

## [0.19.29](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.28...moq-tokio-v0.19.29) - 2026-10-22

### Other

- updated the following local packages: moq-net

## [0.19.28](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.27...moq-tokio-v0.19.28) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.19.27](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.26...moq-tokio-v0.19.27) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.19.26](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.25...moq-tokio-v0.19.26) - 2026-10-14

### Other

- Merge branch 'release' into quest/m0/release-22/fetch

## [0.19.25](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.24...moq-tokio-v0.19.25) - 2026-10-13

### Other

- updated the following local packages: moq-net

## [0.19.24](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.23...moq-tokio-v0.19.24) - 2026-10-11

### Fixed

- *(tokio)* keep a deferred FIN when a send stream drops mid-watch
- *(net)* keep IETF subscriptions alive after a request FIN (backport #4658)

### Other

- Merge pull request #5126 from moq-dev/backport/anonymous-dial-hop

## [0.19.23](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.22...moq-tokio-v0.19.23) - 2026-10-06

### Fixed

- *(moq-tokio)* finite default connection receive window (backport #4605) ([#4858](https://github.com/moq-dev/moq/pull/4858))

## [0.19.22](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.21...moq-tokio-v0.19.22) - 2026-10-05

### Other

- updated the following local packages: moq-net

## [0.19.21](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.20...moq-tokio-v0.19.21) - 2026-10-03

### Added

- *(relay)* drain sessions gracefully over GOAWAY ([#4132](https://github.com/moq-dev/moq/pull/4132))
- *(tokio)* default QUIC idle timeout to 10s ([#4606](https://github.com/moq-dev/moq/pull/4606))
- *(tokio)* deadline accepted handshakes and relay HTTP headers ([#4612](https://github.com/moq-dev/moq/pull/4612))

### Other

- *(moxygen)* Moxygen compatibility ([#4253](https://github.com/moq-dev/moq/pull/4253))

## [0.19.20](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.19...moq-tokio-v0.19.20) - 2026-09-30

### Added

- *(net)* drain queued stream data before a graceful close ([#4430](https://github.com/moq-dev/moq/pull/4430))

### Fixed

- *(net)* send the AUTHORITY setup option from moqt:// clients ([#4578](https://github.com/moq-dev/moq/pull/4578))
- *(moq-net)* a group awaiting its FIN ack still expires and follows priority ([#4534](https://github.com/moq-dev/moq/pull/4534))
- *(tokio)* drive raw stream handshakes per connection ([#4474](https://github.com/moq-dev/moq/pull/4474))
- *(moq-tokio)* iroh honors the configured versions ([#4448](https://github.com/moq-dev/moq/pull/4448))
- *(tokio)* keep a WebTransport session's H3 streams open while it closes ([#4429](https://github.com/moq-dev/moq/pull/4429))
- *(tokio)* drain a GOAWAY predecessor on Connection::close ([#4436](https://github.com/moq-dev/moq/pull/4436))
- *(sock)* resolve an ephemeral reuseport group's port with a plain bind ([#4409](https://github.com/moq-dev/moq/pull/4409))
- *(tokio)* handle IPv6 literals in TLS server names ([#4322](https://github.com/moq-dev/moq/pull/4322))
- *(tokio)* accept a bare IPv6 TLS host name override on WebSocket ([#4405](https://github.com/moq-dev/moq/pull/4405))

### Other

- *(tokio)* isolate TLS root reload tests from shared /tmp ([#4537](https://github.com/moq-dev/moq/pull/4537))
- *(tokio)* match a worker group's full address when counting its sockets ([#4404](https://github.com/moq-dev/moq/pull/4404))
- prove stopped relays and worker groups closed their sockets instead of racing a rebind ([#4408](https://github.com/moq-dev/moq/pull/4408))

## [0.19.19](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.18...moq-tokio-v0.19.19) - 2026-09-27

### Added

- *(net)* the SETUP AUTHORIZATION TOKEN option reaches the verifier ([#4278](https://github.com/moq-dev/moq/pull/4278))

### Fixed

- *(cli)* close the relay connection on SIGINT and SIGTERM ([#4287](https://github.com/moq-dev/moq/pull/4287))

### Other

- fix three load-only test failures at the cause ([#4286](https://github.com/moq-dev/moq/pull/4286))

## [0.19.18](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.17...moq-tokio-v0.19.18) - 2026-09-26

### Added

- end a broadcast with close() in every language ([#4031](https://github.com/moq-dev/moq/pull/4031))

### Fixed

- *(net)* end a track with its session's error when the session dies ([#4120](https://github.com/moq-dev/moq/pull/4120))

## [0.19.17](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.16...moq-tokio-v0.19.17) - 2026-09-26

### Other

- updated the following local packages: moq-net

## [0.19.16](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.15...moq-tokio-v0.19.16) - 2026-09-25

### Fixed

- *(net)* skip a stale warm cache on an IETF rejoin ([#4150](https://github.com/moq-dev/moq/pull/4150))

## [0.19.15](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.14...moq-tokio-v0.19.15) - 2026-09-25

### Fixed

- *(moq-tokio)* release the QUIC socket before Listener::close returns ([#4087](https://github.com/moq-dev/moq/pull/4087))

### Other

- *(moq-tokio)* dial the WebSocket fallback on its own ephemeral port ([#4084](https://github.com/moq-dev/moq/pull/4084))

## [0.19.14](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.13...moq-tokio-v0.19.14) - 2026-09-25

### Added

- *(net)* hide dot-named broadcasts from discovery (moq-lite-07) ([#4060](https://github.com/moq-dev/moq/pull/4060))

### Other

- *(moq-tokio)* fix websocket_forbidden port-collision flake ([#4055](https://github.com/moq-dev/moq/pull/4055))

## [0.19.13](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.12...moq-tokio-v0.19.13) - 2026-09-24

### Other

- updated the following local packages: moq-net

## [0.19.12](https://github.com/moq-dev/moq/compare/moq-tokio-v0.19.11...moq-tokio-v0.19.12) - 2026-09-23

### Other

- update Cargo.toml dependencies

## [0.19.11](https://github.com/moq-dev/moq/releases/tag/moq-tokio-v0.19.11) - 2026-09-23

### Added

- *(relay)* expose reusable embedding lifecycle and test fixture ([#3927](https://github.com/moq-dev/moq/pull/3927))
- *(quic)* [**breaking**] build on moq-noq, the MoQ fork of noq ([#3866](https://github.com/moq-dev/moq/pull/3866))
- *(moq-net)* add moq-transport draft-22 (moqt-22) ([#3858](https://github.com/moq-dev/moq/pull/3858))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(net)* [**breaking**] scope origins with any pattern union and report announce matches ([#3746](https://github.com/moq-dev/moq/pull/3746))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] announce prefixes on every wire; consumers read paths ([#3770](https://github.com/moq-dev/moq/pull/3770))
- *(tokio)* [**breaking**] settle moq-tokio names under their modules ([#3745](https://github.com/moq-dev/moq/pull/3745))
- *(net)* [**breaking**] scope origins with pattern unions ([#3672](https://github.com/moq-dev/moq/pull/3672))
- *(net)* [**breaking**] one name per announce, request, and origin config concept ([#3725](https://github.com/moq-dev/moq/pull/3725))
- [**breaking**] refuse released spellings and drop unused deprecated APIs ([#3719](https://github.com/moq-dev/moq/pull/3719))
- *(tokio)* [**breaking**] own the worker split group ([#3673](https://github.com/moq-dev/moq/pull/3673))
- *(net)* [**breaking**] name stats counter edges started and ended ([#3712](https://github.com/moq-dev/moq/pull/3712))
- *(tokio)* [**breaking**] rename ConnectionStatsReader to connection::Monitor ([#3705](https://github.com/moq-dev/moq/pull/3705))
- *(relay)* admit every session through a moq-auth lease ([#3688](https://github.com/moq-dev/moq/pull/3688))
- *(net)* [**breaking**] advertise wildcard routes with Pattern events ([#3649](https://github.com/moq-dev/moq/pull/3649))
- *(ffi)* [**breaking**] preserve session and stream protocol error details ([#3615](https://github.com/moq-dev/moq/pull/3615))
- *(tokio)* [**breaking**] partition LAN discovery by application ([#3621](https://github.com/moq-dev/moq/pull/3621))
- *(moq-ffi)* expose the reconnect epoch and QUIC stream cap ([#3627](https://github.com/moq-dev/moq/pull/3627))
- *(relay)* merge config with recorded provenance ([#3587](https://github.com/moq-dev/moq/pull/3587))
- *(tokio)* support pinned connection targets ([#3595](https://github.com/moq-dev/moq/pull/3595))
- *(moq-tokio)* expose the QUIC flow-control windows ([#3446](https://github.com/moq-dev/moq/pull/3446))
- *(relay)* [**breaking**] add --auth-api-mode proxy, where the endpoint decides ([#3044](https://github.com/moq-dev/moq/pull/3044))
- *(moq-tokio)* give the quiche backend the shared certificate semantics ([#3418](https://github.com/moq-dev/moq/pull/3418))
- *(net)* [**breaking**] fold serving into origin::Producer::dynamic and let broadcasts announce themselves ([#3400](https://github.com/moq-dev/moq/pull/3400))
- default QUIC backends to noq ([#3342](https://github.com/moq-dev/moq/pull/3342))
- *(tokio)* [**breaking**] run local futures on pinned workers ([#3303](https://github.com/moq-dev/moq/pull/3303))
- *(net)* [**breaking**] resume subscriptions across routes sharing a first hop ([#3312](https://github.com/moq-dev/moq/pull/3312))
- *(net)* [**breaking**] announcements are prefix routes ([#3225](https://github.com/moq-dev/moq/pull/3225))
- *(cli)* complete broadcast, track, and capture-source names at the prompt ([#3156](https://github.com/moq-dev/moq/pull/3156))
- *(net)* [**breaking**] resolve the subscribe start from max age, with Group Start as an absolute floor ([#3158](https://github.com/moq-dev/moq/pull/3158))
- *(sock)* extract the shared listener plumbing and steer the uring endpoint ([#3078](https://github.com/moq-dev/moq/pull/3078))
- *(cli)* [**breaking**] migrate command-line parsing to usage-rs ([#3030](https://github.com/moq-dev/moq/pull/3030))
- *(net)* [**breaking**] run moq-lite machines unboxed over any transport ([#3031](https://github.com/moq-dev/moq/pull/3031))
- *(net)* [**breaking**] inject an explicit Runtime for session timers and machines ([#3007](https://github.com/moq-dev/moq/pull/3007))
- *(moq-tokio)* identify peers by certificate fingerprint ([#2944](https://github.com/moq-dev/moq/pull/2944))
- *(relay)* serve QUIC from pinned per-core workers, steered by connection ID (M1) ([#2921](https://github.com/moq-dev/moq/pull/2921))
- *(rs)* [**breaking**] rename moq-native to moq-tokio ([#2896](https://github.com/moq-dev/moq/pull/2896))

### Fixed

- tighten release APIs and preserve Lite compatibility ([#3933](https://github.com/moq-dev/moq/pull/3933))
- *(tokio)* start jemalloc sampling on demand instead of at startup ([#3919](https://github.com/moq-dev/moq/pull/3919))
- *(tokio)* fail a connect on auth only once every transport has ([#3741](https://github.com/moq-dev/moq/pull/3741))
- adapt main's NVENC VBV test and tokio Url imports to the dev API
- *(moq-tokio)* hold feature-extreme builds to -D warnings ([#3584](https://github.com/moq-dev/moq/pull/3584))
- *(tokio)* compile every subset of the transport features ([#3439](https://github.com/moq-dev/moq/pull/3439))
- *(moq-tokio)* default the GOAWAY redirect policy to same-host ([#3448](https://github.com/moq-dev/moq/pull/3448))
- repair draft-20 merge regressions ([#3301](https://github.com/moq-dev/moq/pull/3301))
- *(tokio)* require explicit QUIC crypto providers ([#3210](https://github.com/moq-dev/moq/pull/3210))
- *(moq-tokio)* check isolated feature builds ([#3150](https://github.com/moq-dev/moq/pull/3150))
- *(relay)* give the io_uring listener its certificate and mTLS ([#3116](https://github.com/moq-dev/moq/pull/3116))
- *(moq-tokio)* enforce peer identity configuration ([#3040](https://github.com/moq-dev/moq/pull/3040))
- *(tokio)* [**breaking**] leave process signals to the owner of the accept loop ([#2952](https://github.com/moq-dev/moq/pull/2952))
- *(cli)* [**breaking**] refuse the renamed flags with a migration instead of ignoring them ([#2915](https://github.com/moq-dev/moq/pull/2915))

### Other

- *(moq-sock)* [**breaking**] complete groups before serving ([#3832](https://github.com/moq-dev/moq/pull/3832))
- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- *(net)* [**breaking**] drive time and cache cleanup explicitly ([#3825](https://github.com/moq-dev/moq/pull/3825))
- *(quic)* [**breaking**] keep only the noq backend ([#3811](https://github.com/moq-dev/moq/pull/3811))
- *(tokio)* make API shapes type-safe ([#3816](https://github.com/moq-dev/moq/pull/3816))
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914
- *(tokio)* skip cert reload when the host cannot start an inotify watcher
- *(tokio)* skip the bare-filename watch probe when inotify is exhausted
- *(tokio)* watch certs from a unique tempdir, skip if inotify is exhausted
- merge main into dev
- merge main into dev
- merge main into dev
- *(tokio)* one abort-on-drop guard per crate instead of five ([#3472](https://github.com/moq-dev/moq/pull/3472))
- *(moq-sock)* [**breaking**] centralize reuseport group formation ([#3414](https://github.com/moq-dev/moq/pull/3414))
- Merge remote-tracking branch 'origin/dev' into dev
- Merge remote-tracking branch 'origin/main' into dev
- Merge main into dev
- Merge main into dev
- Merge main into dev
- *(net)* [**breaking**] name the hop identifier Hop, and fix three API shapes the review found ([#3252](https://github.com/moq-dev/moq/pull/3252))
- *(rs)* [**breaking**] keep dependency errors out of public APIs ([#3243](https://github.com/moq-dev/moq/pull/3243))
- merge main into dev
- Merge updated dev
- Merge remote-tracking branch 'origin/dev' into claude/merge-main-into-dev-3057
- Merge remote-tracking branch 'origin/main' into dev
- Merge remote-tracking branch 'origin/dev' into dev
- Merge branch 'main' into dev
- *(net)* [**breaking**] replace the Latency type with a plain `max_age` duration ([#2955](https://github.com/moq-dev/moq/pull/2955))
- Merge remote-tracking branch 'origin/main' into claude/merge-main-into-dev-b9f056
- merge main into dev
- *(net)* [**breaking**] make the origin lifecycle caller-driven ([#2897](https://github.com/moq-dev/moq/pull/2897))

### Changed

- [**breaking**] `connection::Monitor::presence` reports `sessions_started` / `sessions_ended`.
- [**breaking**] `origin::spawn()` uses `origin::Config::default()`; explicit configurations use `origin::spawn_config(config)`.

### Added

- `Request::remote_addr`, `local_addr`, `server_name`, and `alpn` report what the transport saw; `PeerIdentity::name` and `issuer` read the leaf certificate.
- `Client::with_origin` and `Server::with_origin` publish and subscribe through one shared origin.
- *(tokio)* [**breaking**] partition LAN discovery by a DNS-SD application (`mdns::App`)

### Fixed

- *(tokio)* a 403 on the WebSocket fallback no longer fails a connect whose QUIC arm is still in flight

## [0.19.10](https://github.com/moq-dev/moq/compare/moq-native-v0.19.9...moq-native-v0.19.10) - 2026-08-13

### Added

- *(native)* start dialing before the AAAA answer lands ([#2749](https://github.com/moq-dev/moq/pull/2749))
- *(bindings)* expose incoming request path and query ([#2738](https://github.com/moq-dev/moq/pull/2738))

### Fixed

- *(net)* keep a live-edge subscriber at the live edge across a takeover ([#2785](https://github.com/moq-dev/moq/pull/2785))
- *(native)* make a build with one transport compile again ([#2780](https://github.com/moq-dev/moq/pull/2780))
- *(native)* generate protocol version help ([#2719](https://github.com/moq-dev/moq/pull/2719))

## [0.19.9](https://github.com/moq-dev/moq/compare/moq-native-v0.19.8...moq-native-v0.19.9) - 2026-08-07

### Added

- *(libmoq)* add a client config handle, and advanced settings to the OBS plugin ([#2650](https://github.com/moq-dev/moq/pull/2650))

### Fixed

- *(moq-native)* serve the configured server over tcp:// and unix:// ([#2689](https://github.com/moq-dev/moq/pull/2689))

## [0.19.8](https://github.com/moq-dev/moq/compare/moq-native-v0.19.7...moq-native-v0.19.8) - 2026-08-06

### Added

- *(moq-native)* classify, pace, and publish accept(2) failures ([#2687](https://github.com/moq-dev/moq/pull/2687))
- fail-fast retries: jittered backoff bounded by time, not error type ([#2647](https://github.com/moq-dev/moq/pull/2647))

### Fixed

- *(net)* let the accepting side pick the retention window when the wire carries none ([#2657](https://github.com/moq-dev/moq/pull/2657))

## [0.19.7](https://github.com/moq-dev/moq/compare/moq-native-v0.19.6...moq-native-v0.19.7) - 2026-08-05

### Added

- *(native)* race resolved addresses Happy Eyeballs style when dialing ([#2594](https://github.com/moq-dev/moq/pull/2594))

### Fixed

- *(rtmp,native)* close two keep-alive gaps on the accept side ([#2644](https://github.com/moq-dev/moq/pull/2644))
- *(native)* bound Client::connect so a silent peer can't wedge reconnect ([#2622](https://github.com/moq-dev/moq/pull/2622))

## [0.19.6](https://github.com/moq-dev/moq/compare/moq-native-v0.19.5...moq-native-v0.19.6) - 2026-08-03

### Fixed

- *(moq-native)* dial the resolver's first choice, not the first family match ([#2592](https://github.com/moq-dev/moq/pull/2592))
- *(native)* send the request path and query in the SETUP on every URI-less transport ([#2572](https://github.com/moq-dev/moq/pull/2572))

### Other

- add Client::with_peer_hop for peers that declare no identity ([#2577](https://github.com/moq-dev/moq/pull/2577))

## [0.19.5](https://github.com/moq-dev/moq/compare/moq-native-v0.19.4...moq-native-v0.19.5) - 2026-07-31

### Added

- *(relay)* expose internal nodes endpoint ([#2555](https://github.com/moq-dev/moq/pull/2555))

## [0.19.4](https://github.com/moq-dev/moq/compare/moq-native-v0.19.3...moq-native-v0.19.4) - 2026-07-29

### Added

- *(net)* fail over across redundant publishers via per-peer route selection ([#2473](https://github.com/moq-dev/moq/pull/2473))

### Fixed

- *(moq-boy,moq-native)* dial the relay via --client-connect again ([#2551](https://github.com/moq-dev/moq/pull/2551))

## [0.19.3](https://github.com/moq-dev/moq/compare/moq-native-v0.19.2...moq-native-v0.19.3) - 2026-07-25

### Fixed

- *(net)* tear down idle upstream subscriptions ([#2500](https://github.com/moq-dev/moq/pull/2500))

## [0.19.2](https://github.com/moq-dev/moq/compare/moq-native-v0.19.1...moq-native-v0.19.2) - 2026-07-24

### Added

- *(moq-net)* linger a broadcast across an ungraceful source loss ([#2469](https://github.com/moq-dev/moq/pull/2469))
- *(native)* default quinn and quiche to delay-based congestion control ([#2468](https://github.com/moq-dev/moq/pull/2468))

## [0.19.1](https://github.com/moq-dev/moq/compare/moq-native-v0.19.0...moq-native-v0.19.1) - 2026-07-23

### Added

- *(native)* capture qlog traces on the quinn, quiche, and noq backends ([#2451](https://github.com/moq-dev/moq/pull/2451))

### Other

- *(rust)* pin the toolchain and correct the MSRV claims ([#2462](https://github.com/moq-dev/moq/pull/2462))

## [0.19.0](https://github.com/moq-dev/moq/compare/moq-native-v0.18.3...moq-native-v0.19.0) - 2026-07-22

### Added

- *(moq-native)* expose a congestion control knob on every QUIC backend ([#2432](https://github.com/moq-dev/moq/pull/2432))
- *(net)* route by cumulative cost on lite-06 announcements ([#2424](https://github.com/moq-dev/moq/pull/2424))
- *(net)* [**breaking**] accept an empty PATH and default it to "" across protocols ([#2414](https://github.com/moq-dev/moq/pull/2414))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- *(stats)* [**breaking**] collect traffic counters in the model layer ([#2427](https://github.com/moq-dev/moq/pull/2427))
- Merge branch 'main' into dev
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- Merge branch 'main' into dev

## [0.18.3](https://github.com/moq-dev/moq/compare/moq-native-v0.18.2...moq-native-v0.18.3) - 2026-07-18

### Fixed

- *(moq-native)* silence gso_disabled dead-code in default builds ([#2360](https://github.com/moq-dev/moq/pull/2360))

### Other

- *(deps)* bump the cargo group across 1 directory with 3 updates ([#2273](https://github.com/moq-dev/moq/pull/2273))

## [0.18.2](https://github.com/moq-dev/moq/compare/moq-native-v0.18.1...moq-native-v0.18.2) - 2026-07-16

### Fixed

- *(moq-native)* accept SNI-less raw QUIC connections ([#2294](https://github.com/moq-dev/moq/pull/2294))

### Other

- *(moq-native)* ignore flaky quiche_webtransport (SIGSEGV on CI) ([#2300](https://github.com/moq-dev/moq/pull/2300))

## [0.18.1](https://github.com/moq-dev/moq/compare/moq-native-v0.18.0...moq-native-v0.18.1) - 2026-07-15

### Fixed

- *(moq-gst)* reconnect the moqsink publisher instead of dying on transport death ([#2240](https://github.com/moq-dev/moq/pull/2240))

## [0.18.0](https://github.com/moq-dev/moq/compare/moq-native-v0.17.8...moq-native-v0.18.0) - 2026-07-12

### Added

- *(moq-native)* add quic::Client/quic::Server transport config ([#2161](https://github.com/moq-dev/moq/pull/2161))

## [0.17.8](https://github.com/moq-dev/moq/compare/moq-native-v0.17.7...moq-native-v0.17.8) - 2026-07-09

### Added

- *(moq-native)* optional client TLS host_name (SNI) override ([#2107](https://github.com/moq-dev/moq/pull/2107))
- *(moq-net,js/net)* add moq-transport draft-19 (moqt-19) ([#2106](https://github.com/moq-dev/moq/pull/2106))

### Fixed

- *(moq-native)* compile for target_os="android" under jni 0.22 ([#2105](https://github.com/moq-dev/moq/pull/2105))

## [0.17.7](https://github.com/moq-dev/moq/compare/moq-native-v0.17.6...moq-native-v0.17.7) - 2026-07-05

### Other

- *(deps)* bump the cargo group with 9 updates ([#2098](https://github.com/moq-dev/moq/pull/2098))

## [0.17.6](https://github.com/moq-dev/moq/compare/moq-native-v0.17.5...moq-native-v0.17.6) - 2026-07-04

### Added

- *(moq-mux)* Opus audio over MPEG-TS (import + export) ([#1965](https://github.com/moq-dev/moq/pull/1965))
- *(moq-net)* moq-lite-05 SETUP message + PATH parameter ([#1954](https://github.com/moq-dev/moq/pull/1954))

### Fixed

- *(moq-native)* verify server certs with the OS platform verifier ([#1968](https://github.com/moq-dev/moq/pull/1968))

### Other

- resolve client protocol versions once, thread into QUIC backends ([#2065](https://github.com/moq-dev/moq/pull/2065))
- Enable TCP keepalive on the HTTP/WebSocket listener and RTMP client ([#2069](https://github.com/moq-dev/moq/pull/2069))
- Move the connect URL and connect/serve loops into moq-native ([#2048](https://github.com/moq-dev/moq/pull/2048))
- [codex] Future-proof moq-net metadata structs ([#2046](https://github.com/moq-dev/moq/pull/2046))
- Fold the internal listener into --server-bind (one authenticated accept path) ([#1974](https://github.com/moq-dev/moq/pull/1974))
- *(rs)* upgrade reqwest 0.12 -> 0.13 across the workspace ([#1972](https://github.com/moq-dev/moq/pull/1972))

## [0.17.5](https://github.com/moq-dev/moq/compare/moq-native-v0.17.4...moq-native-v0.17.5) - 2026-06-30

### Added

- *(moq-rtmp)* RTMP/E-RTMP gateway + enhanced-RTMP FLV codecs on main ([#1914](https://github.com/moq-dev/moq/pull/1914))
- *(moq-relay)* reuse client TLS for outbound auth HTTP; make --client-tls-* flags consistent ([#1901](https://github.com/moq-dev/moq/pull/1901))
- *(moq-native)* unified client TLS verification + quiche backend support ([#1902](https://github.com/moq-dev/moq/pull/1902))

### Other

- [codex] support relay HTTPS cert arrays ([#1932](https://github.com/moq-dev/moq/pull/1932))

## [0.17.4](https://github.com/moq-dev/moq/compare/moq-native-v0.17.3...moq-native-v0.17.4) - 2026-06-23

### Added

- *(relay)* unauthenticated internal listener over qmux (tcp:// + unix://) ([#1810](https://github.com/moq-dev/moq/pull/1810))

### Fixed

- *(moq-native)* back off when a session flaps instead of busy-looping ([#1806](https://github.com/moq-dev/moq/pull/1806))

### Other

- Skip dual-stack bind tests when the host lacks IPv6 ([#1878](https://github.com/moq-dev/moq/pull/1878))
- release ([#1774](https://github.com/moq-dev/moq/pull/1774))

## [0.17.3](https://github.com/moq-dev/moq/compare/moq-native-v0.17.2...moq-native-v0.17.3) - 2026-06-19

### Added

- *(relay)* close sessions when the token/cert expires ([#1789](https://github.com/moq-dev/moq/pull/1789))

### Fixed

- *(moq-native)* keep has_peer_certificate as deprecated, release 0.17.3 ([#1790](https://github.com/moq-dev/moq/pull/1790))

## [0.17.2](https://github.com/moq-dev/moq/compare/moq-native-v0.17.1...moq-native-v0.17.2) - 2026-06-17

### Fixed

- *(moq-relay,moq-native)* stop the cert-reload busy loop, then dedupe FileWatcher ([#1773](https://github.com/moq-dev/moq/pull/1773))

### Other

- release ([#1676](https://github.com/moq-dev/moq/pull/1676))

## [0.17.1](https://github.com/moq-dev/moq/compare/moq-native-v0.17.0...moq-native-v0.17.1) - 2026-06-16

### Added

- *(moq-native)* mTLS + preferred_address on the noq backend ([#1741](https://github.com/moq-dev/moq/pull/1741))
- *(moq-native)* add --tls-system-roots to trust custom and system roots together ([#1711](https://github.com/moq-dev/moq/pull/1711))
- *(moq-native)* enable BBR3 congestion control on the noq backend ([#1706](https://github.com/moq-dev/moq/pull/1706))
- certificate pinning for native and browser clients ([#1698](https://github.com/moq-dev/moq/pull/1698))
- *(moq-native)* support mTLS client certificates and `preferred_address` on the noq backend, bringing it to parity with quinn.

### Fixed

- *(moq-native)* watch current dir for bare-filename certs ([#1751](https://github.com/moq-dev/moq/pull/1751))
- *(moq-net)* don't tear down session on unauthorized announce-interest ([#1717](https://github.com/moq-dev/moq/pull/1717))
- *(native)* surface terminal auth connect errors ([#1649](https://github.com/moq-dev/moq/pull/1649))

### Other

- *(moq-native)* bump to 0.17.1 to unblock moq-relay release ([#1755](https://github.com/moq-dev/moq/pull/1755))
- Windows support: dual-stack IPv4/IPv6 sockets, setup.bat, and `just dev` ([#1732](https://github.com/moq-dev/moq/pull/1732))
- *(moq-native)* remove tokio-console instrumentation ([#1699](https://github.com/moq-dev/moq/pull/1699))
- *(demo,doc)* drop redundant /anon prefix from localhost URLs ([#1688](https://github.com/moq-dev/moq/pull/1688))

### Changed

- *(moq-native)* rename `Error::MtlsQuinnOnly` to `Error::MtlsUnsupported`; mTLS now works on both the quinn and noq backends.

## [0.17.0](https://github.com/moq-dev/moq/compare/moq-native-v0.16.3...moq-native-v0.17.0) - 2026-06-10

### Added

- *(moq-relay)* reload TLS certs on filesystem change instead of SIGUSR1 ([#1630](https://github.com/moq-dev/moq/pull/1630))

### Fixed

- *(moq-relay)* classify malformed auth-API JSON as an upstream 502

### Other

- Revert accidental commit 24d25604 (moq-native connect/reconnect refactor)
- *(moq-native)* migrate from anyhow to thiserror ([#1651](https://github.com/moq-dev/moq/pull/1651))

## [0.16.3](https://github.com/moq-dev/moq/compare/moq-native-v0.16.2...moq-native-v0.16.3) - 2026-06-03

### Other

- *(deps)* bump the cargo group (with code fixes for rand/rubato/rcgen) ([#1603](https://github.com/moq-dev/moq/pull/1603))

## [0.16.2](https://github.com/moq-dev/moq/compare/moq-native-v0.16.1...moq-native-v0.16.2) - 2026-06-02

### Other

- enable WebSocket keep-alive on the client path ([#1580](https://github.com/moq-dev/moq/pull/1580))

## [0.16.1](https://github.com/moq-dev/moq/compare/moq-native-v0.16.0...moq-native-v0.16.1) - 2026-05-30

### Other

- route Android logs to logcat ([#1541](https://github.com/moq-dev/moq/pull/1541))

## [0.16.0](https://github.com/moq-dev/moq/compare/moq-native-v0.15.0...moq-native-v0.16.0) - 2026-05-30

### Fixed

- *(changelog)* repair malformed CHANGELOGs blocking release-plz ([#1511](https://github.com/moq-dev/moq/pull/1511))

### Other

- auto-reconnect sessions; conducer-based Reconnect notifications ([#1544](https://github.com/moq-dev/moq/pull/1544))
- scope mTLS grants to the connection URL path ([#1535](https://github.com/moq-dev/moq/pull/1535))
- stop downgrading WebSocket clients to moq-lite-02 ([#1523](https://github.com/moq-dev/moq/pull/1523))
- lint shell, workflows, TOML, Nix, and justfiles via nix devShell ([#1519](https://github.com/moq-dev/moq/pull/1519))
- advertise QUIC preferred_address in the server config ([#1512](https://github.com/moq-dev/moq/pull/1512))
- *(jemalloc)* drop runtime activation; fixes moq-boy startup crash ([#1509](https://github.com/moq-dev/moq/pull/1509))
- release ([#1493](https://github.com/moq-dev/moq/pull/1493))

## [0.15.0](https://github.com/moq-dev/moq/compare/moq-native-v0.14.4...moq-native-v0.15.0) - 2026-05-25

### Other

- convert to a moq-native example ([#1494](https://github.com/moq-dev/moq/pull/1494))
- release ([#1475](https://github.com/moq-dev/moq/pull/1475))
- *(rs)* add cargo-deny and resolve outstanding advisories ([#1486](https://github.com/moq-dev/moq/pull/1486))

## [0.14.4](https://github.com/moq-dev/moq/compare/moq-native-v0.14.3...moq-native-v0.14.4) - 2026-05-23

### Other

- Add stats via MoQ broadcasts ([#1442](https://github.com/moq-dev/moq/pull/1442))
- Make reconnect timeout mandatory with 5-minute default ([#1443](https://github.com/moq-dev/moq/pull/1443))

## [0.14.3](https://github.com/moq-dev/moq/compare/moq-native-v0.14.2...moq-native-v0.14.3) - 2026-05-21

### Other

- Add audio encoder reconfiguration ([#1362](https://github.com/moq-dev/moq/pull/1362))

## [0.14.2](https://github.com/moq-dev/moq/compare/moq-native-v0.14.1...moq-native-v0.14.2) - 2026-05-20

### Other

- rename moq-lite package to moq-net ([#1428](https://github.com/moq-dev/moq/pull/1428))

## [0.14.1](https://github.com/moq-dev/moq/compare/moq-native-v0.14.0...moq-native-v0.14.1) - 2026-05-18

### Fixed

- bump web-transport-iroh to 0.4 to unbreak cargo update ([#1421](https://github.com/moq-dev/moq/pull/1421))

### Other

- Add draft-ietf-moq-transport-18 support ([#1418](https://github.com/moq-dev/moq/pull/1418))

## [0.14.0](https://github.com/moq-dev/moq/compare/moq-native-v0.13.13...moq-native-v0.14.0) - 2026-05-07

### Fixed

- *(config)* accept single string or array for TOML list fields ([#1377](https://github.com/moq-dev/moq/pull/1377))

### Other

- Fix DNS resolution to prefer matching address family ([#1379](https://github.com/moq-dev/moq/pull/1379))
- Revert moq-lite FETCH/Subscription API changes ([#1372](https://github.com/moq-dev/moq/pull/1372))
- relocate jemalloc helper; wire it into moq-boy ([#1360](https://github.com/moq-dev/moq/pull/1360))
- backport Subscription model API for FETCH readiness ([#1348](https://github.com/moq-dev/moq/pull/1348))
- hop-based clustering ([#1322](https://github.com/moq-dev/moq/pull/1322))

## [0.13.13](https://github.com/moq-dev/moq/compare/moq-native-v0.13.12...moq-native-v0.13.13) - 2026-04-19

### Other

- resolve DNS hostnames in --server-bind ([#1332](https://github.com/moq-dev/moq/pull/1332))
- Add README files for Rust crates ([#1284](https://github.com/moq-dev/moq/pull/1284))
- Clarify group delivery semantics with recv_group and next_group_ordered ([#1324](https://github.com/moq-dev/moq/pull/1324))

## [0.13.11](https://github.com/moq-dev/moq/compare/moq-native-v0.13.10...moq-native-v0.13.11) - 2026-04-15

### Other

- Add mTLS support for moq-relay ([#1299](https://github.com/moq-dev/moq/pull/1299))

## [0.13.10](https://github.com/moq-dev/moq/compare/moq-native-v0.13.9...moq-native-v0.13.10) - 2026-04-09

### Other

- Add automatic reconnection with exponential backoff ([#1246](https://github.com/moq-dev/moq/pull/1246))

## [0.13.9](https://github.com/moq-dev/moq/compare/moq-native-v0.13.8...moq-native-v0.13.9) - 2026-04-07

### Added

- *(moq-native)* support websocket-only client ([#1235](https://github.com/moq-dev/moq/pull/1235))

## [0.13.8](https://github.com/moq-dev/moq/compare/moq-native-v0.13.7...moq-native-v0.13.8) - 2026-04-07

### Other

- Increase QUIC idle timeout to 30s and keep-alive to 5s ([#1221](https://github.com/moq-dev/moq/pull/1221))

## [0.13.7](https://github.com/moq-dev/moq/compare/moq-native-v0.13.6...moq-native-v0.13.7) - 2026-04-03

### Other

- Add moq-relay release workflow and Nix cache configuration ([#1178](https://github.com/moq-dev/moq/pull/1178))
- Update dependencies including breaking changes ([#1175](https://github.com/moq-dev/moq/pull/1175))

## [0.13.6](https://github.com/moq-dev/moq/compare/moq-native-v0.13.5...moq-native-v0.13.6) - 2026-03-18

### Other

- Improve the connect logging. ([#1131](https://github.com/moq-dev/moq/pull/1131))
- Remove unused dev-dependencies and bump @moq/qmux ([#1126](https://github.com/moq-dev/moq/pull/1126))
- Bump @moq/qmux to 0.0.4

## [0.13.5](https://github.com/moq-dev/moq/compare/moq-native-v0.13.4...moq-native-v0.13.5) - 2026-03-16

### Other

- update Cargo.toml dependencies

## [0.13.4](https://github.com/moq-dev/moq/compare/moq-native-v0.13.3...moq-native-v0.13.4) - 2026-03-13

### Other

- Switch to qmux with ALPN negotiation and TLS 1.2 ([#1096](https://github.com/moq-dev/moq/pull/1096))
- Fix iroh test and add noq backend tests ([#1093](https://github.com/moq-dev/moq/pull/1093))
- Fix clippy large_enum_variant warning for RequestKind ([#1092](https://github.com/moq-dev/moq/pull/1092))

## [0.13.2](https://github.com/moq-dev/moq/compare/moq-native-v0.13.1...moq-native-v0.13.2) - 2026-03-03

### Fixed

- prevent panic in Server::close() on ctrl+c ([#982](https://github.com/moq-dev/moq/pull/982))

### Other

- release ([#1039](https://github.com/moq-dev/moq/pull/1039))
- Add broadcast integration tests and fix producer cache handling ([#1011](https://github.com/moq-dev/moq/pull/1011))
- Replace --alpn with --client-version / --server-version ([#1009](https://github.com/moq-dev/moq/pull/1009))
- Replace tokio::sync::watch with custom Producer/Subscriber ([#996](https://github.com/moq-dev/moq/pull/996))

## [0.13.0](https://github.com/moq-dev/moq/compare/moq-native-v0.12.2...moq-native-v0.13.0) - 2026-02-12

### Other

- Reduce the moq-lite API size ([#943](https://github.com/moq-dev/moq/pull/943))
- (AI) Initial moq-transport-15 support ([#930](https://github.com/moq-dev/moq/pull/930))
- (AI) Add support for quiche to moq-native ([#928](https://github.com/moq-dev/moq/pull/928))

## [0.12.2](https://github.com/moq-dev/moq/compare/moq-native-v0.12.1...moq-native-v0.12.2) - 2026-02-09

### Other

- Revert ipv4 and fix tls.disable-verify in TOML ([#918](https://github.com/moq-dev/moq/pull/918))

## [0.12.1](https://github.com/moq-dev/moq/compare/moq-native-v0.12.0...moq-native-v0.12.1) - 2026-02-03

### Other

- Tweak a few small things the AI merge missed. ([#876](https://github.com/moq-dev/moq/pull/876))
- Remove Produce struct and simplify API ([#875](https://github.com/moq-dev/moq/pull/875))

## [0.12.0](https://github.com/moq-dev/moq/compare/moq-native-v0.11.0...moq-native-v0.12.0) - 2026-01-24

### Other

- Add a builder pattern for constructing clients/servers ([#862](https://github.com/moq-dev/moq/pull/862))
- Add #[non_exhaustive] to moq-native configuration. ([#850](https://github.com/moq-dev/moq/pull/850))
- moq-native: Implement QUIC-LB compatible CID generation ([#848](https://github.com/moq-dev/moq/pull/848))
- Fix bugs with WebSocket fallback ([#844](https://github.com/moq-dev/moq/pull/844))
- upgrade to Rust edition 2024 ([#838](https://github.com/moq-dev/moq/pull/838))

## [0.11.0](https://github.com/moq-dev/moq/compare/moq-native-v0.10.1...moq-native-v0.11.0) - 2026-01-10

### Added

- iroh support ([#794](https://github.com/moq-dev/moq/pull/794))

### Other

- support WebSocket fallback for clients ([#812](https://github.com/moq-dev/moq/pull/812))
- Add debug features to moq-native ([#806](https://github.com/moq-dev/moq/pull/806))
- Certificate reloading ([#774](https://github.com/moq-dev/moq/pull/774))

## [0.10.1](https://github.com/moq-dev/moq/compare/moq-native-v0.10.0...moq-native-v0.10.1) - 2025-12-13

### Other

- kixelated -> moq-dev ([#749](https://github.com/moq-dev/moq/pull/749))
- Fix some deployment stuff. ([#747](https://github.com/moq-dev/moq/pull/747))

## [0.10.0](https://github.com/moq-dev/moq/compare/moq-native-v0.9.6...moq-native-v0.10.0) - 2025-11-26

### Other

- Upgrade web-transport ([#680](https://github.com/moq-dev/moq/pull/680))
- Add moqt:// support. ([#659](https://github.com/moq-dev/moq/pull/659))
- Allow --tls-disable-verify without false. ([#648](https://github.com/moq-dev/moq/pull/648))

## [0.9.0](https://github.com/moq-dev/moq/compare/moq-native-v0.8.4...moq-native-v0.9.0) - 2025-10-25

### Other

- Fix an arg collision with --tls-root and --cluster-root ([#637](https://github.com/moq-dev/moq/pull/637))

## [0.8.4](https://github.com/moq-dev/moq/compare/moq-native-v0.8.3...moq-native-v0.8.4) - 2025-10-18

### Other

- Fix a potential race with append_group ([#600](https://github.com/moq-dev/moq/pull/600))

## [0.8.3](https://github.com/moq-dev/moq/compare/moq-native-v0.8.2...moq-native-v0.8.3) - 2025-09-05

### Added

- *(moq-native)* support raw QUIC sessions with `moql://` URLs ([#578](https://github.com/moq-dev/moq/pull/578))

## [0.8.2](https://github.com/moq-dev/moq/compare/moq-native-v0.8.1...moq-native-v0.8.2) - 2025-09-04

### Other

- Support aws_lc_rs or ring in moq-native ([#574](https://github.com/moq-dev/moq/pull/574))

## [0.8.0](https://github.com/moq-dev/moq/compare/moq-native-v0.7.7...moq-native-v0.8.0) - 2025-09-04

### Other

- Add WebSocket fallback support ([#570](https://github.com/moq-dev/moq/pull/570))

## [0.7.7](https://github.com/moq-dev/moq/compare/moq-native-v0.7.6...moq-native-v0.7.7) - 2025-08-12

### Other

- Less verbose errors, using % instead of ? ([#521](https://github.com/moq-dev/moq/pull/521))

## [0.7.6](https://github.com/moq-dev/moq/compare/moq-native-v0.7.5...moq-native-v0.7.6) - 2025-07-31

### Other

- updated the following local packages: moq-lite

## [0.7.5](https://github.com/moq-dev/moq/compare/moq-native-v0.7.4...moq-native-v0.7.5) - 2025-07-22

### Other

- Use Nix to build Docker images, supporting environment variables instead of TOML ([#486](https://github.com/moq-dev/moq/pull/486))
- Reject WebTransport connections early ([#479](https://github.com/moq-dev/moq/pull/479))

## [0.7.4](https://github.com/moq-dev/moq/compare/moq-native-v0.7.3...moq-native-v0.7.4) - 2025-07-19

### Other

- updated the following local packages: moq-lite

## [0.7.3](https://github.com/moq-dev/moq/compare/moq-native-v0.7.2...moq-native-v0.7.3) - 2025-07-16

### Other

- Remove hang-wasm and fix some minor things. ([#465](https://github.com/moq-dev/moq/pull/465))

## [0.7.2](https://github.com/moq-dev/moq/compare/moq-native-v0.7.1...moq-native-v0.7.2) - 2025-06-29

### Other

- Revamp auth one last time... for now. ([#453](https://github.com/moq-dev/moq/pull/453))

## [0.7.1](https://github.com/moq-dev/moq/compare/moq-native-v0.7.0...moq-native-v0.7.1) - 2025-06-16

### Fixed

- args for tls generate need to be without the port number ([#413](https://github.com/moq-dev/moq/pull/413))

### Other

- Default to the first certificate when SNI matching fails. ([#414](https://github.com/moq-dev/moq/pull/414))

## [0.7.0](https://github.com/moq-dev/moq/compare/moq-native-v0.6.9...moq-native-v0.7.0) - 2025-06-03

### Other

- Add support for authentication tokens ([#399](https://github.com/moq-dev/moq/pull/399))

## [0.6.9](https://github.com/moq-dev/moq/compare/moq-native-v0.6.8...moq-native-v0.6.9) - 2025-05-21

### Other

- Split into Rust/Javascript halves and rebrand as moq-lite/hang ([#376](https://github.com/moq-dev/moq/pull/376))

## [0.6.8](https://github.com/moq-dev/moq/compare/moq-native-v0.6.7...moq-native-v0.6.8) - 2025-03-09

### Other

- Less aggressive idle timeout. ([#351](https://github.com/moq-dev/moq/pull/351))

## [0.6.7](https://github.com/moq-dev/moq/compare/moq-native-v0.6.6...moq-native-v0.6.7) - 2025-03-01

### Other

- updated the following local packages: moq-transfork

## [0.6.6](https://github.com/moq-dev/moq/compare/moq-native-v0.6.5...moq-native-v0.6.6) - 2025-02-13

### Other

- Have moq-native return web_transport_quinn. ([#331](https://github.com/moq-dev/moq/pull/331))

## [0.6.5](https://github.com/moq-dev/moq/compare/moq-native-v0.6.4...moq-native-v0.6.5) - 2025-01-30

### Other

- Plane UI work ([#316](https://github.com/moq-dev/moq/pull/316))

## [0.6.4](https://github.com/moq-dev/moq/compare/moq-native-v0.6.3...moq-native-v0.6.4) - 2025-01-24

### Other

- updated the following local packages: moq-transfork

## [0.6.3](https://github.com/moq-dev/moq/compare/moq-native-v0.6.2...moq-native-v0.6.3) - 2025-01-16

### Other

- Remove the useless openssl dependency. ([#295](https://github.com/moq-dev/moq/pull/295))

## [0.6.2](https://github.com/moq-dev/moq/compare/moq-native-v0.6.1...moq-native-v0.6.2) - 2025-01-16

### Other

- Retry connections to cluster nodes ([#290](https://github.com/moq-dev/moq/pull/290))
- Switch to aws_lc_rs ([#287](https://github.com/moq-dev/moq/pull/287))
- Support fetching fingerprint via native clients. ([#286](https://github.com/moq-dev/moq/pull/286))
- Initial WASM contribute ([#283](https://github.com/moq-dev/moq/pull/283))

## [0.6.1](https://github.com/moq-dev/moq/compare/moq-native-v0.6.0...moq-native-v0.6.1) - 2025-01-13

### Other

- update Cargo.lock dependencies

## [0.6.0](https://github.com/moq-dev/moq/compare/moq-native-v0.5.10...moq-native-v0.6.0) - 2025-01-13

### Other

- Raise the keep-alive. ([#278](https://github.com/moq-dev/moq/pull/278))
- Replace mkcert with rcgen* ([#273](https://github.com/moq-dev/moq/pull/273))

## [0.5.10](https://github.com/moq-dev/moq/compare/moq-native-v0.5.9...moq-native-v0.5.10) - 2024-12-12

### Other

- Add support for RUST_LOG again. ([#267](https://github.com/moq-dev/moq/pull/267))

## [0.5.9](https://github.com/moq-dev/moq/compare/moq-native-v0.5.8...moq-native-v0.5.9) - 2024-12-04

### Other

- Move moq-gst and moq-web into the workspace. ([#258](https://github.com/moq-dev/moq/pull/258))

## [0.5.8](https://github.com/moq-dev/moq/compare/moq-native-v0.5.7...moq-native-v0.5.8) - 2024-11-26

### Other

- updated the following local packages: moq-transfork

## [0.5.7](https://github.com/moq-dev/moq/compare/moq-native-v0.5.6...moq-native-v0.5.7) - 2024-11-23

### Other

- updated the following local packages: moq-transfork

## [0.5.6](https://github.com/moq-dev/moq/compare/moq-native-v0.5.5...moq-native-v0.5.6) - 2024-11-07

### Other

- Add some more/better logging. ([#227](https://github.com/moq-dev/moq/pull/227))
- Auto upgrade dependencies with release-plz ([#224](https://github.com/moq-dev/moq/pull/224))

## [0.5.5](https://github.com/moq-dev/moq/compare/moq-native-v0.5.4...moq-native-v0.5.5) - 2024-10-29

### Other

- Karp API improvements ([#220](https://github.com/moq-dev/moq/pull/220))

## [0.5.4](https://github.com/moq-dev/moq/compare/moq-native-v0.5.3...moq-native-v0.5.4) - 2024-10-28

### Other

- updated the following local packages: moq-transfork

## [0.5.3](https://github.com/moq-dev/moq/compare/moq-native-v0.5.2...moq-native-v0.5.3) - 2024-10-27

### Other

- update Cargo.toml dependencies

## [0.5.2](https://github.com/moq-dev/moq/compare/moq-native-v0.5.1...moq-native-v0.5.2) - 2024-10-18

### Other

- updated the following local packages: moq-transfork

## [0.2.2](https://github.com/moq-dev/moq/compare/moq-native-v0.2.1...moq-native-v0.2.2) - 2024-07-24

### Other
- Add sslkeylogfile envvar for debugging ([#173](https://github.com/moq-dev/moq/pull/173))

## [0.2.1](https://github.com/moq-dev/moq/compare/moq-native-v0.2.0...moq-native-v0.2.1) - 2024-06-03

### Other
- Revert "filter DNS query results to only include addresses that our quic endpoint can use ([#166](https://github.com/moq-dev/moq/pull/166))"
- filter DNS query results to only include addresses that our quic endpoint can use ([#166](https://github.com/moq-dev/moq/pull/166))
- Remove Cargo.lock from moq-transport
