# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-relay-v0.22.6...moq-relay-v0.22.7) - 2026-12-26

### Added

- *(webrtc)* serve WHIP and WHEP as ICE-lite with bounded pending sessions ([#14215](https://github.com/moq-dev/moq/pull/14215))
- *(kixel-net,moq-net,moq-relay)* push tracks to one listener over kixel links ([#14095](https://github.com/moq-dev/moq/pull/14095))
- *(kixel-net)* forward 1:1 datagram flows across links and relays ([#14069](https://github.com/moq-dev/moq/pull/14069))
- *(relay)* report forced drain sessions by grant tier ([#13994](https://github.com/moq-dev/moq/pull/13994))
- *(net)* retry a first connect closed with TOO_MANY_REQUESTS ([#13910](https://github.com/moq-dev/moq/pull/13910))
- *(net)* count a Kixel link's announcements, withdrawals, and route closes in stats ([#13898](https://github.com/moq-dev/moq/pull/13898))
- *(kixel-net)* carry each end's Implementation in a link's SETUP ([#13897](https://github.com/moq-dev/moq/pull/13897))
- *(moq-uring)* one UDP port for QUIC, WebRTC, and SRT on io_uring ([#13565](https://github.com/moq-dev/moq/pull/13565))
- *(relay)* carry kixel tunnels over the handoff link ([#13537](https://github.com/moq-dev/moq/pull/13537))
- *(relay)* keep cluster routes for sessions that stay on a draining relay ([#13393](https://github.com/moq-dev/moq/pull/13393))
- *(relay)* serve every HTTP listener with progress deadlines ([#13339](https://github.com/moq-dev/moq/pull/13339))
- *(auth)* let an auth server attach metadata to a connection ([#13270](https://github.com/moq-dev/moq/pull/13270))
- *(tokio)* key the cluster listener's stateless resets by role ([#13243](https://github.com/moq-dev/moq/pull/13243))
- *(net)* limit the ranges a client's subscriptions may list ([#13229](https://github.com/moq-dev/moq/pull/13229))
- *(relay)* report per-session stats in /sessions and build info in /metrics ([#13098](https://github.com/moq-dev/moq/pull/13098))
- *(moq-lite)* omit frame sizes from lite-08 metadata ([#12414](https://github.com/moq-dev/moq/pull/12414))
- *(auth)* grant 1:1 tunnel dial and accept rights ([#12842](https://github.com/moq-dev/moq/pull/12842))
- *(relay)* warn on expired TLS certificates and expose cert metrics ([#13092](https://github.com/moq-dev/moq/pull/13092))
- *(cli)* group help, explain startup failures and reuse relay certificate pairs ([#13105](https://github.com/moq-dev/moq/pull/13105))
- *(relay)* add /ready, which fails once a shutdown drain starts ([#13096](https://github.com/moq-dev/moq/pull/13096))
- *(srt)* serve SRT on the QUIC port's demux, and abort silent ingests ([#13042](https://github.com/moq-dev/moq/pull/13042))
- *(relay)* serve QUIC from one worker per core by default on Linux ([#12880](https://github.com/moq-dev/moq/pull/12880))
- *(relay)* report the serving stream for active subscriptions ([#12751](https://github.com/moq-dev/moq/pull/12751))
- *(relay)* scope activity snapshots by absolute path prefix ([#12716](https://github.com/moq-dev/moq/pull/12716))
- *(qmux)* pace live session grants over TCP, TLS and WebSocket ([#12717](https://github.com/moq-dev/moq/pull/12717))
- *(relay)* report forced cluster links within the drain total ([#12673](https://github.com/moq-dev/moq/pull/12673))

### Fixed

- *(relay)* fail fast without auth and share the generated certificate with web.https ([#14216](https://github.com/moq-dev/moq/pull/14216))
- *(relay)* cap an IPv6 /48's share of handshakes and /announced reads ([#14235](https://github.com/moq-dev/moq/pull/14235))
- *(net)* cap per-session AUTH, discovery, and PROBE streams ([#14189](https://github.com/moq-dev/moq/pull/14189))
- *(relay)* bound unfinished TCP handshakes and /announced reads per source ([#14190](https://github.com/moq-dev/moq/pull/14190))
- *(relay)* start a handoff's drain once the new relay has the old one's routes ([#14131](https://github.com/moq-dev/moq/pull/14131))
- *(packaging)* run moq-relay as a static user and repair first-hour installs ([#14169](https://github.com/moq-dev/moq/pull/14169))
- *(tokio,relay,uring)* reject URL smuggling through Host and CONNECT ([#14182](https://github.com/moq-dev/moq/pull/14182))
- *(kongest)* do not read a stalled host as a capacity drop ([#14129](https://github.com/moq-dev/moq/pull/14129))
- *(relay)* map HTTP /fetch errors to their status and release stalled readers ([#14122](https://github.com/moq-dev/moq/pull/14122))
- *(relay)* include in-flight HTTP reads in a draining relay's final stats ([#13908](https://github.com/moq-dev/moq/pull/13908))
- *(kuic)* reset a client whose handshake a restarted server never confirmed ([#13981](https://github.com/moq-dev/moq/pull/13981))
- *(relay)* keep shared as the default runtime.workers on Linux ([#13754](https://github.com/moq-dev/moq/pull/13754))
- *(relay)* dial a LAN peer as its latest advertisement says ([#13739](https://github.com/moq-dev/moq/pull/13739))
- *(relay)* report an ordinary close the lease hears of first ([#13723](https://github.com/moq-dev/moq/pull/13723))
- *(relay)* report the drain's reason for sessions it cuts at the deadline ([#13694](https://github.com/moq-dev/moq/pull/13694))
- *(relay)* keep a hung successor from holding up the old relay's drain ([#13689](https://github.com/moq-dev/moq/pull/13689))
- *(crypto)* end an unrooted certificate chain with its leaf ([#13677](https://github.com/moq-dev/moq/pull/13677))
- *(net)* stop two groups trading a subscription's credit slot forever ([#13488](https://github.com/moq-dev/moq/pull/13488))
- *(stats,relay)* finish a draining relay's stats once its accepted sessions leave ([#13432](https://github.com/moq-dev/moq/pull/13432))
- *(net)* deliver or report every group an ordered reader was owed when a session dies ([#13184](https://github.com/moq-dev/moq/pull/13184))
- *(kixel-net)* scope a GOAWAY to its session and stop sending DRAIN ([#13424](https://github.com/moq-dev/moq/pull/13424))
- *(relay,tokio)* require verified TLS schemes for LAN peers and pin localhost ([#13411](https://github.com/moq-dev/moq/pull/13411))
- *(kixel-net)* resolve route exports once per change ([#13366](https://github.com/moq-dev/moq/pull/13366))
- revert unreleased 0.22 audit APIs and internalize cluster reset key ([#13279](https://github.com/moq-dev/moq/pull/13279))
- *(net)* take back from the copies what a front reopens ([#13345](https://github.com/moq-dev/moq/pull/13345))
- *(kuic)* charge the send window for the memory it holds ([#13330](https://github.com/moq-dev/moq/pull/13330))
- *(kuic)* hold a stream slot until all its state is gone ([#13355](https://github.com/moq-dev/moq/pull/13355))
- *(kongest)* recover KBR's bandwidth after a collapsed link heals ([#13316](https://github.com/moq-dev/moq/pull/13316))
- *(relay)* reach every credential with a revalidate push ([#13320](https://github.com/moq-dev/moq/pull/13320))
- *(stats)* build a root view's tracks only while someone reads them ([#13313](https://github.com/moq-dev/moq/pull/13313))
- *(tokio,auth,relay)* bound the fingerprint fetch and pin localhost ([#13315](https://github.com/moq-dev/moq/pull/13315))
- *(cli,relay)* apply a grant in moq --listen through the relay's code ([#13310](https://github.com/moq-dev/moq/pull/13310))
- *(net)* a group read asks its route again once that route recovers ([#13185](https://github.com/moq-dev/moq/pull/13185))
- *(auth)* treat a 401 with a Basic challenge as unavailable ([#13300](https://github.com/moq-dev/moq/pull/13300))
- *(net)* keep two relays from feeding each other a dead broadcast ([#13230](https://github.com/moq-dev/moq/pull/13230))
- *(net,js)* keep readers when a connection leaves its session ([#12999](https://github.com/moq-dev/moq/pull/12999))
- *(auth)* judge a client certificate chain once, at the handshake ([#13205](https://github.com/moq-dev/moq/pull/13205))
- *(net)* ask again for a group a narrower reader's OLD named ([#13189](https://github.com/moq-dev/moq/pull/13189))
- *(net)* stop a relay spinning on a backfill it drops in the same poll ([#13181](https://github.com/moq-dev/moq/pull/13181))
- *(kuic)* detect one-way cuts within three probe intervals ([#12832](https://github.com/moq-dev/moq/pull/12832))
- *(net)* a relay out of cache keeps a legacy viewer's live group ([#12878](https://github.com/moq-dev/moq/pull/12878))
- *(relay)* print one error prefix, log the internal listener, and correct stale docs ([#13036](https://github.com/moq-dev/moq/pull/13036))
- *(auth)* log why a session was refused, and warn on a wrong auth-server secret ([#12993](https://github.com/moq-dev/moq/pull/12993))
- *(kuic)* pace split Initial flights through handshake retries ([#12715](https://github.com/moq-dev/moq/pull/12715))
- *(relay)* stop stream accept loops before handoff GOAWAY ([#12730](https://github.com/moq-dev/moq/pull/12730))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(net,relay,kuic)* compare warm relays against cold ones over random scripts ([#14144](https://github.com/moq-dev/moq/pull/14144))
- *(cli,bench)* split the CLI guide per verb and the bench README per suite ([#14163](https://github.com/moq-dev/moq/pull/14163))
- *(kuic,relay,hls)* split the connection, cluster, and export monoliths ([#14164](https://github.com/moq-dev/moq/pull/14164))
- prune counted weekly benches, drill-sensitivity, and lite-06 steady ([#14119](https://github.com/moq-dev/moq/pull/14119))
- Add U2 equal-cost Service::Stream balancing and NO_CAPACITY rerouting ([#14068](https://github.com/moq-dev/moq/pull/14068))
- *(relay)* consolidate the cluster, auth, config, and web suites ([#13945](https://github.com/moq-dev/moq/pull/13945))
- *(cli,relay)* check the CLI and relay docs against their specs and routes ([#14008](https://github.com/moq-dev/moq/pull/14008))
- Replace http-cache-reqwest and reqwest-middleware in moq-relay ([#14007](https://github.com/moq-dev/moq/pull/14007))
- In-process observer for drained stats reports ([#13997](https://github.com/moq-dev/moq/pull/13997))
- Drop sysinfo from moq-relay: read host and cgroup v1 memory directly ([#13986](https://github.com/moq-dev/moq/pull/13986))
- delete stale pre-0.15 smoke, pre-kuic bench, and moved-package shims ([#13976](https://github.com/moq-dev/moq/pull/13976))
- *(kixel)* pin what keeps a link from exchanging routes, and drop the AttachMode spike ([#13899](https://github.com/moq-dev/moq/pull/13899))
- Consolidate and speed up moq-relay and moq-cli integration suites ([#13936](https://github.com/moq-dev/moq/pull/13936))
- deduplicate Nightly and move heavy daily suites to weekly runs ([#13895](https://github.com/moq-dev/moq/pull/13895))
- align QMux datagrams, --max-age help, and relay README with the code ([#13871](https://github.com/moq-dev/moq/pull/13871))
- *(net,tokio,relay)* gate the unreleased kixel APIs behind _kixel ([#13766](https://github.com/moq-dev/moq/pull/13766))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- *(relay)* drive the pre-run trigger deadline on a manual clock ([#13685](https://github.com/moq-dev/moq/pull/13685))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- Deliver arrived tunnel bytes after a peer's clean link close ([#13502](https://github.com/moq-dev/moq/pull/13502))
- Run hop-by-hop MoQ as a kixel-00-wip service on opt-in 0.22.x relays ([#13471](https://github.com/moq-dev/moq/pull/13471))
- Add limit refusal reason across moq-auth, moq-net, moq-relay, and stats ([#13501](https://github.com/moq-dev/moq/pull/13501))
- Count egress stats only for requests that are served ([#13494](https://github.com/moq-dev/moq/pull/13494))
- Add native Service::Stream unicast forwarding to kixel-net and opt-in moq-relay ([#13303](https://github.com/moq-dev/moq/pull/13303))
- *(moq-relay)* excuse only a three-relay routing loop in the fault sweep ([#13416](https://github.com/moq-dev/moq/pull/13416))
- *(moq-relay)* delete the stale seeded bulk-transfer quic_sim test ([#13287](https://github.com/moq-dev/moq/pull/13287))
- *(relay)* wait for a drill's relay before the test process exits ([#13155](https://github.com/moq-dev/moq/pull/13155))
- Random fault schedules run against a simulated relay cluster ([#12829](https://github.com/moq-dev/moq/pull/12829))
- *(net)* a viewer joining a track no longer wakes everyone watching it ([#13051](https://github.com/moq-dev/moq/pull/13051))
- *(moq-net)* shrink an idle session's futures and shared state ([#12877](https://github.com/moq-dev/moq/pull/12877))
- *(kuic)* land every simulated datagram from one task ([#13028](https://github.com/moq-dev/moq/pull/13028))
- stop three flakes that race a port or a retransmitted dial ([#12994](https://github.com/moq-dev/moq/pull/12994))
- *(relay)* keep quic_sim's concurrent bulk transfers under nextest's slow threshold ([#12905](https://github.com/moq-dev/moq/pull/12905))
- fix stale agent instructions ([#12811](https://github.com/moq-dev/moq/pull/12811))
- Prepare Phase 1 moq crates for wasm32-wasip1 ([#12760](https://github.com/moq-dev/moq/pull/12760))
- Route MoQ requests over selected sessions without mesh gossip ([#12742](https://github.com/moq-dev/moq/pull/12742))
- A relay answers a range FETCH by its upstream source ([#12725](https://github.com/moq-dev/moq/pull/12725))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- *(rs)* gate explicit panics in six untrusted-input crates ([#12703](https://github.com/moq-dev/moq/pull/12703))
- *(relay)* measure viewer progress after the uplink route returns ([#12719](https://github.com/moq-dev/moq/pull/12719))
- *(net,relay)* cut idle session auth heap by 59% ([#12701](https://github.com/moq-dev/moq/pull/12701))
- Address validation and bounded per-source admission on the cluster QUIC listener ([#12687](https://github.com/moq-dev/moq/pull/12687))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

### Added

- `[kixel]` (`--kixel`, off by default) takes and dials experimental `kixel-00-wip` connections ahead of every MoQ version. One carries a peer's MoQ session and its 1:1 byte-stream tunnels, which run between clients and across the cluster under the `dial` and `accept` grants. MoQ over them ends subscription loops between any number of relays, which `moq-lite-07` does only between two. The relay a client connects to attaches that connection's grant metadata to each tunnel it dials. Across a `[handoff]` they cross between the old and the new relay where both enable it. `Cluster::tunnels` opens and accepts them from an embedding application, behind the private `_kixel` feature and exempt from semver, and `connect` entries take `dial` and `accept` to say where a scoped peer may.
- `PeerLink::run` manages backoff, GOAWAY handover and relay shutdown for a peer dialed over an embedder’s transport.
- QMux sessions over `tcp://`, `tls://`, `unix://` and WebSocket now enforce publish and subscribe caps, including changes at revalidation. HTTP `/fetch` and `/announced` still refuse capped grants.
- `Cluster::scope` returns a `cluster::Admitted` for a session the embedder accepts on its own transport, under a lease from `Auth::admit` or `Lease::new`. `Admitted::serve(handshake, registration)` runs it as the relay runs its own accepted sessions: it refuses a dial of the relay itself, applies the session's origins, stats, and limits, clears any origin the `moq_net::Server` set for a direction the session was not admitted for, counts it in the drain, abandons a SETUP reply still pending at the drain deadline, and supervises it. `Admitted::limits` reports its limits.
- `Cluster::peer_link(Link)` returns the origin handles, session limits, stats, and drain count of a cluster peer link the embedder dials on its own transport, and `PeerLink::drain` drains its session as the relay drains the links it dials. The relay's own dials take theirs from the same place.
- An embedder that accepts sessions on a transport of its own builds the request with `Auth::request(Transport::Embedded, ..)` and sets `identity` to the peer that transport verified; `Auth::admit` hands both to the auth server or an in-process `Admission` unchanged. `Accepted::with_identity` reports one for a session handed to `Connection::accepted`, and `GET /sessions` lists and filters on it once the connection is built with `with_sessions(relay.sessions().clone())`; `Connection::accepted` does not register a session otherwise.
- `web::Https::resolver` answers the HTTPS listener's handshakes first from a rustls `ResolvesServerCert`, falling back to `cert` and `key` when it returns `None`; a resolver alone is enough. It is programmatic only and refused without an HTTPS listener.
- A connection lease revoked with `Reason::Reconnect` drains its session as a shutdown does, with a GOAWAY back to this relay, while the relay keeps running: the session keeps its grant until the client leaves or the deadline passes, `drain_timeout` from the revocation or the deadline of a shutdown already under way. An in-band credential revoked with it is withdrawn like any other unless it is the last one holding the session, which drains the same way; a shutdown starting mid-drain counts the session in its `Drained` summary. Otherwise `connection::supervise` aborts the session for every other reason.
- `shutdown::Observer::forced_by_tier` reports how many accepted sessions the drain deadline force-closed under each grant tier, counting a session whose tier a re-check moved under the new one.
- `[web.https]` without a certificate of its own serves the one `--listen-tls-generate` made, so one self-signed certificate covers WebTransport and `wss://` in local development.
- `web::Https::acme_tls_alpn01` answers ACME's TLS-ALPN-01 challenge (RFC 8737) on the HTTPS listener: a ClientHello offering `acme-tls/1` completes its handshake on the resolver's certificate under a config that offers only that ALPN and never resumes a session, then closes. It needs `web::Https::resolver` and is programmatic only.
- Routes served by `listener::Server::tcp` can extract the client's address as `ConnectInfo<SocketAddr>`.

### Changed

- A WebTransport client that offers several protocols gets the relay's most preferred one, on tokio and io_uring alike, rather than the first of its own list the relay knows.

### Fixed

- `moq-relay` started without `--auth-url` or `--auth-public` fails before binding any listener, with an error naming both flags.
- Across a `[handoff]`, the old relay starts draining only once the new one has its routes, or after `drain_timeout`. A cluster peer that moved over before then lost the broadcasts of the clients staying on the old relay. The new relay still serves at once.
- HTTP `/fetch` answers a failed read with the status of its cause (`401`, `403`, `429`, `502`, or `504`) instead of `500` for all but a miss, and logs each failure.
- A client that stops reading an HTTP `/fetch` response no longer holds its upstream subscription and auth lease for more than 30s, or past the lease's end, when `listen.timeout` is off.
- A draining relay waits for the responses in flight on its public HTTP listeners, up to `drain_timeout`, so its final stats include reads from `/fetch` and embedder routes while those responses finish. Those listeners close each HTTP/1 connection after its response, and send HTTP/2 connections a `GOAWAY`.
- Debug builds of `moq-relay` no longer overflow the default 1 MiB Windows main stack when a publisher connects.
- A cluster link the relay dialed, draining with no accepted session left, holds again for a session counted after the last one left, until it leaves too. A session counted in the same wakeup the link goes idle now holds it too, instead of the close starting under it.
- The io_uring runtime refuses a shared TLS policy next to any `listen.tls` setting, including `require` and `resolver`, instead of silently ignoring them.
- `Config::merge` with a config file keeps `listen.tls.identity`, `listen.tls.require`, `listen.tls.resolver`, `connect.tls.identity`, and `web.https.resolver`, which the file's TOML round trip used to reset.
- LAN discovery pins no certificate fingerprint next to `listen.tls.resolver`, which may serve the dialed name with another certificate. Peers verify by name, so `--cluster-lan` then needs `--cluster-node`.

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.22.5...moq-relay-v0.22.6) - 2026-12-24

### Other

- updated the following local packages: moq-net, kuic, moq-tokio, moq-uring, qmux, moq-auth, moq-stats

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.22.4...moq-relay-v0.22.5) - 2026-12-24

### Fixed

- fixup! fix(auth): judge a client certificate chain once, at the handshake (backport #13205)
- *(auth)* judge a client certificate chain once, at the handshake (backport #13205)

### Other

- *(relay)* measure viewer progress after the uplink route returns (backport #12719)

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.22.3...moq-relay-v0.22.4) - 2026-12-20

### Added

- `PeerLink::run` manages backoff, GOAWAY handover and relay shutdown for a peer dialed over an embedder’s transport.
- WebSocket sessions now accept capped grants and enforce publish and subscribe rates on the upgraded stream, including changes at revalidation. HTTP `/fetch` and `/announced` still refuse capped grants.
- `Cluster::scope` returns a `cluster::Admitted` for a session the embedder accepts on its own transport, under a lease from `Auth::admit` or `Lease::new`. `Admitted::serve(handshake, registration)` runs it as the relay runs its own accepted sessions: it refuses a dial of the relay itself, applies the session's origins, stats, and limits, clears any origin the `moq_net::Server` set for a direction the session was not admitted for, counts it in the drain, abandons a SETUP reply still pending at the drain deadline, and supervises it. `Admitted::limits` reports its limits.
- `Cluster::peer_link(Link)` returns the origin handles, session limits, stats, and drain count of a cluster peer link the embedder dials on its own transport, and `PeerLink::drain` drains its session as the relay drains the links it dials. The relay's own dials take theirs from the same place.
- An embedder that accepts sessions on a transport of its own builds the request with `Auth::request(Transport::Embedded, ..)` and sets `identity` to the peer that transport verified; `Auth::admit` hands both to the auth server or an in-process `Admission` unchanged. `Accepted::with_identity` reports one for a session handed to `Connection::accepted`, and `GET /sessions` lists and filters on it once the connection is built with `with_sessions(relay.sessions().clone())`; `Connection::accepted` does not register a session otherwise.
- `web::Https::resolver` answers the HTTPS listener's handshakes first from a rustls `ResolvesServerCert`, falling back to `cert` and `key` when it returns `None`; a resolver alone is enough. It is programmatic only and refused without an HTTPS listener.
- A connection lease revoked with `Reason::Reconnect` drains its session as a shutdown does, with a GOAWAY back to this relay, while the relay keeps running: the session keeps its grant until the client leaves or the deadline passes, `drain_timeout` from the revocation or the deadline of a shutdown already under way. An in-band credential revoked with it is withdrawn like any other unless it is the last one holding the session, which drains the same way; a shutdown starting mid-drain counts the session in its `Drained` summary. Otherwise `connection::supervise` aborts the session for every other reason.
- `web::Https::acme_tls_alpn01` answers ACME's TLS-ALPN-01 challenge (RFC 8737) on the HTTPS listener: a ClientHello offering `acme-tls/1` completes its handshake on the resolver's certificate under a config that offers only that ALPN and never resumes a session, then closes. It needs `web::Https::resolver` and is programmatic only.

### Fixed

- Debug builds of `moq-relay` no longer overflow the default 1 MiB Windows main stack when a publisher connects.
- A cluster link the relay dialed, draining with no accepted session left, holds again for a session counted after the last one left, until it leaves too. A session counted in the same wakeup the link goes idle now holds it too, instead of the close starting under it.
- The io_uring runtime refuses a shared TLS policy next to any `listen.tls` setting, including `require` and `resolver`, instead of silently ignoring them.
- `Config::merge` with a config file keeps `listen.tls.identity`, `listen.tls.require`, `listen.tls.resolver`, `connect.tls.identity`, and `web.https.resolver`, which the file's TOML round trip used to reset.
- LAN discovery pins no certificate fingerprint next to `listen.tls.resolver`, which may serve the dialed name with another certificate. Peers verify by name, so `--cluster-lan` then needs `--cluster-node`.

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.22.2...moq-relay-v0.22.3) - 2026-12-13

### Other

- updated the following local packages: moq-net, kuic, qmux, moq-tokio, moq-auth, moq-stats, moq-uring

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.22.1...moq-relay-v0.22.2) - 2026-12-11

### Other

- *(net)* bound a lite-07 peer's per-announcement cost at the announce cap ([#10998](https://github.com/moq-dev/moq/pull/10998))

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.22.0...moq-relay-v0.22.1) - 2026-12-08

### Other

- head the shipped 0.22.0 changelog entries under their versions

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.19...moq-relay-v0.22.0) - 2026-12-06

### Added

- `test_config()` returns the `Config` that `test_relay()` starts, and `TestRelay::start(Config)` starts a relay from it, so a test can enable stats and read them through `Relay::stats` without hand-building a relay.
- QUIC and WebTransport sessions on the tokio and io_uring listeners enforce a grant's bitrate caps: a `publish` cap paces what the relay receives and a `subscribe` cap what it sends. Unions take the highest cap and an uncapped grant lifts it; a re-checked cap reaches the live session. WebSocket and HTTP refuse a capped grant at connect, in band, and at revalidation. Every QUIC session starts with only the SETUP's flow-control credit, opened once admitted.

### Changed

- [**breaking**] Auth token roles hold path patterns directly, matching release; a capped role is enforced or refused, never dropped.
- [**breaking**] A grant with a field the relay does not know refuses the session, and one it cannot read or accept closes it for good as `Unauthorized`, logged as the auth server's fault. Requests carry `relay`. `auth::Token` holds an `Access` per role and a `link` in place of `peer` and `upstream`.
- [**breaking**] `Cluster::new` returns `(Cluster, Driver)` instead of spawning the origin driver and cache governor, and `Started::run` polls every peer dial, the `--cluster-api-url` reconciler, and LAN discovery on its own task ([#7626](https://github.com/moq-dev/moq/pull/7626)).

- Auth requests distinguish `webtransport` from native `quic`. Upgrade auth servers before relays: older servers reject the new value. Rust and JavaScript auth parsers now map future transport names to `unknown`.
- `listen.timeout` bounds auth admission as part of the handshake, replacing the fixed ten-second admission timeout, so an auth server answering `connect` late is admitted within the deadline and `"0"` waits through admission too. HTTP reads bound admission by the web listener's timeout. `Auth::admit` and `Cluster::admit` no longer time out on their own; the caller owns the deadline. In-band token verification keeps its ten-second bound.

## [0.17.19](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.18...moq-relay-v0.17.19) - 2026-12-02

### Fixed

- *(relay)* drop result_large_err expects that http 1.6 no longer trips
- *(relay)* keep test relays off process signals ([#6986](https://github.com/moq-dev/moq/pull/6986))

## [0.17.18](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.17...moq-relay-v0.17.18) - 2026-11-23

### Fixed

- *(relay)* redial a cluster peer from the first backoff ceiling once an attempt connected (backport)
- *(moq-net)* an ended front bounces its path's announce

## [0.17.17](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.16...moq-relay-v0.17.17) - 2026-11-15

### Other

- update Cargo.toml dependencies

## [0.17.16](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.15...moq-relay-v0.17.16) - 2026-11-11

### Other

- updated the following local packages: moq-net, moq-tokio, moq-uring, moq-stats

## [0.17.15](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.14...moq-relay-v0.17.15) - 2026-11-08

### Other

- updated the following local packages: moq-net, moq-tokio, moq-uring, moq-stats

## [0.17.14](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.13...moq-relay-v0.17.14) - 2026-11-06

### Other

- update Cargo.lock dependencies

## [0.17.13](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.12...moq-relay-v0.17.13) - 2026-11-05

### Fixed

- *(relay)* backport HTTP response and ops-listener hardening

## [0.17.12](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.11...moq-relay-v0.17.12) - 2026-11-03

### Other

- Merge remote-tracking branch 'origin/release' into iter/log-secrets-release
- Merge remote-tracking branch 'origin/release' into iter/log-secrets-release

## [0.17.11](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.10...moq-relay-v0.17.11) - 2026-11-03

### Fixed

- *(auth)* backport dot-segment and redirect refusals
- *(tokio)* refuse SETUP paths on URI bindings and keep iroh keys private on release

### Other

- Merge remote-tracking branch 'origin/release' into backport/dot-segment-auth-redirect
- Merge remote-tracking branch 'origin/release' into backport/outbound-trust

## [0.17.10](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.9...moq-relay-v0.17.10) - 2026-10-30

### Added

- *(relay)* bound advertised hop paths with a cluster setting (backport #6427)
- *(relay)* expose control byte counters (backport #6235)
- *(relay)* expose announce metrics (backport #5696)

### Fixed

- *(relay)* keep cluster peers on a draining relay until it closes (backport #6423)

## [0.17.9](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.8...moq-relay-v0.17.9) - 2026-10-28

### Other

- update Cargo.toml dependencies

## [0.17.8](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.7...moq-relay-v0.17.8) - 2026-10-22

### Other

- update Cargo.lock dependencies

## [0.17.7](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.6...moq-relay-v0.17.7) - 2026-10-16

### Other

- updated the following local packages: moq-net, moq-tokio, moq-uring, moq-stats

## [0.17.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.5...moq-relay-v0.17.6) - 2026-10-16

### Other

- updated the following local packages: moq-net, moq-tokio, moq-uring, moq-stats

## [0.17.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.4...moq-relay-v0.17.5) - 2026-10-14

### Other

- updated the following local packages: moq-net, moq-tokio, moq-uring, moq-stats

## [0.17.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.3...moq-relay-v0.17.4) - 2026-10-13

### Other

- updated the following local packages: moq-net, moq-tokio, moq-uring, moq-stats

## [0.17.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.2...moq-relay-v0.17.3) - 2026-10-11

### Other

- update Cargo.lock dependencies

## [0.17.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.1...moq-relay-v0.17.2) - 2026-10-06

### Added

- *(stats)* linger an empty group broadcast before unannouncing it (backport #4871)

## [0.17.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.17.0...moq-relay-v0.17.1) - 2026-10-05

### Fixed

- *(relay)* serialize the SIGINT tests in shutdown_signal

## [0.17.0](https://github.com/moq-dev/moq/compare/moq-relay-v0.16.0...moq-relay-v0.17.0) - 2026-10-03

### Added

- *(relay)* drain sessions gracefully over GOAWAY ([#4132](https://github.com/moq-dev/moq/pull/4132))
- *(tokio)* default QUIC idle timeout to 10s ([#4606](https://github.com/moq-dev/moq/pull/4606))
- *(tokio)* deadline accepted handshakes and relay HTTP headers ([#4612](https://github.com/moq-dev/moq/pull/4612))

### Fixed

- *(net)* a subscriber hands its cursors off to a park's cache ([#4698](https://github.com/moq-dev/moq/pull/4698))
- *(relay)* [**breaking**] remove cluster gossip discovery ([#4601](https://github.com/moq-dev/moq/pull/4601))

## [0.16.0](https://github.com/moq-dev/moq/compare/moq-relay-v0.15.8...moq-relay-v0.16.0) - 2026-09-30

### Added

- *(net)* relays stamp an unknown publisher with a per-connection hop
- *(net)* read a subtree through an origin mount ([#4271](https://github.com/moq-dev/moq/pull/4271))

### Fixed

- *(relay)* pass packaged service config positionally ([#4469](https://github.com/moq-dev/moq/pull/4469))
- *(sock)* resolve an ephemeral reuseport group's port with a plain bind ([#4409](https://github.com/moq-dev/moq/pull/4409))
- *(auth)* make grant expiry exact, dropping the clock-skew grace ([#4368](https://github.com/moq-dev/moq/pull/4368))
- *(cli)* refuse a client CA under --auth-public on a listener ([#4364](https://github.com/moq-dev/moq/pull/4364))
- *(net)* refuse chained and wildcard origin mounts in any order ([#4362](https://github.com/moq-dev/moq/pull/4362))
- *(auth)* [**breaking**] restore 0.14 auth parity ([#4319](https://github.com/moq-dev/moq/pull/4319))

### Other

- one rpm repo command that works on DNF4 and DNF5 ([#4567](https://github.com/moq-dev/moq/pull/4567))
- Merge remote-tracking branch 'origin/main' into quest/m1/cluster-publisher-in-place
- prove stopped relays and worker groups closed their sockets instead of racing a rebind ([#4408](https://github.com/moq-dev/moq/pull/4408))

## [0.15.8](https://github.com/moq-dev/moq/compare/moq-relay-v0.15.7...moq-relay-v0.15.8) - 2026-09-27

### Added

- *(net)* the SETUP AUTHORIZATION TOKEN option reaches the verifier ([#4278](https://github.com/moq-dev/moq/pull/4278))

### Fixed

- *(auth)* root public and mTLS rules at / ([#4318](https://github.com/moq-dev/moq/pull/4318))

## [0.15.7](https://github.com/moq-dev/moq/compare/moq-relay-v0.15.6...moq-relay-v0.15.7) - 2026-09-26

### Added

- end a broadcast with close() in every language ([#4031](https://github.com/moq-dev/moq/pull/4031))

### Fixed

- *(auth)* keep accepted grants on fixed expiry deadlines ([#4237](https://github.com/moq-dev/moq/pull/4237))

### Other

- origin narrowing joins auth, drop relay peer set, plan hop-list routing ([#4158](https://github.com/moq-dev/moq/pull/4158))
- rename CLAUDE.md to AGENTS.md ([#4235](https://github.com/moq-dev/moq/pull/4235))
- *(relay)* run the outage lease test on the real clock ([#4244](https://github.com/moq-dev/moq/pull/4244))

## [0.15.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.15.5...moq-relay-v0.15.6) - 2026-09-26

### Other

- updated the following local packages: moq-net, moq-auth, moq-tokio, moq-uring, moq-stats

## [0.15.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.15.4...moq-relay-v0.15.5) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-tokio, moq-auth, moq-uring, moq-stats

## [0.15.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.15.3...moq-relay-v0.15.4) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-tokio, moq-uring, moq-stats

## [0.15.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.15.2...moq-relay-v0.15.3) - 2026-09-25

### Added

- *(net)* hide dot-named broadcasts from discovery (moq-lite-07) ([#4060](https://github.com/moq-dev/moq/pull/4060))
- *(relay)* retag a live session's stats when a re-check moves its tier ([#4057](https://github.com/moq-dev/moq/pull/4057))
- *(net)* an announce says whether its route entered here or from a peer ([#3972](https://github.com/moq-dev/moq/pull/3972))
- *(cli)* add `moq fetch` to read one group of a track ([#3965](https://github.com/moq-dev/moq/pull/3965))
- *(moq-uring)* report a session's peer address and SNI to auth ([#4056](https://github.com/moq-dev/moq/pull/4056))

### Other

- *(relay)* run the drills over a seeded, impaired UDP path ([#4054](https://github.com/moq-dev/moq/pull/4054))

## [0.15.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.15.1...moq-relay-v0.15.2) - 2026-09-24

### Fixed

- *(relay)* fix the lease deadline on tokio's clock and pause the outage test ([#3969](https://github.com/moq-dev/moq/pull/3969))

## [0.15.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.15.0...moq-relay-v0.15.1) - 2026-09-23

### Fixed

- *(ci)* repair nightly builds hidden behind the first failure ([#3956](https://github.com/moq-dev/moq/pull/3956))
- *(relay)* follow usage-rs 6.11.1 moving env aliases under FlagMeta::extra ([#4006](https://github.com/moq-dev/moq/pull/4006))
- *(relay)* gate the per-worker accept loop on _quic ([#3968](https://github.com/moq-dev/moq/pull/3968))

### Other

- *(drill)* retarget mutations after the dev merge ([#3953](https://github.com/moq-dev/moq/pull/3953))
- *(quest)* return to milestones ([#3962](https://github.com/moq-dev/moq/pull/3962))

## [0.15.0](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.18...moq-relay-v0.15.0) - 2026-09-23

### Added

- *(relay)* expose reusable embedding lifecycle and test fixture ([#3927](https://github.com/moq-dev/moq/pull/3927))
- *(moq-net)* add moq-transport draft-22 (moqt-22) ([#3858](https://github.com/moq-dev/moq/pull/3858))
- *(gateway)* [**breaking**] align embedding APIs ([#3818](https://github.com/moq-dev/moq/pull/3818))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(net)* [**breaking**] scope origins with any pattern union and report announce matches ([#3746](https://github.com/moq-dev/moq/pull/3746))
- *(relay)* push a re-check to live sessions ([#3778](https://github.com/moq-dev/moq/pull/3778))
- *(auth)* [**breaking**] one type per contract concept ([#3776](https://github.com/moq-dev/moq/pull/3776))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] announce prefixes on every wire; consumers read paths ([#3770](https://github.com/moq-dev/moq/pull/3770))
- *(tokio)* [**breaking**] settle moq-tokio names under their modules ([#3745](https://github.com/moq-dev/moq/pull/3745))
- *(native)* default the QUIC backend to noq ([#3757](https://github.com/moq-dev/moq/pull/3757))

### Fixed

- tighten release APIs and preserve Lite compatibility ([#3933](https://github.com/moq-dev/moq/pull/3933))
- *(relay)* match the uring driver's terminal error ([#3860](https://github.com/moq-dev/moq/pull/3860))
- *(ci)* repair nightly and meta-review failures ([#3799](https://github.com/moq-dev/moq/pull/3799))
- *(auth)* end a session when a re-check no longer grants ([#3774](https://github.com/moq-dev/moq/pull/3774))
- *(net)* drop origin source track when last reader leaves

### Other

- *(rs)* report the crate version, drop the git-describe build scripts ([#3912](https://github.com/moq-dev/moq/pull/3912))
- pin rust 1.98.1 so macOS 27 loads our stripped dylibs ([#3904](https://github.com/moq-dev/moq/pull/3904))
- *(uring)* [**breaking**] derive worker and steering identity from the socket ([#3865](https://github.com/moq-dev/moq/pull/3865))
- *(quest)* mirror branches in the quest tree ([#3855](https://github.com/moq-dev/moq/pull/3855))
- *(moq-sock)* [**breaking**] complete groups before serving ([#3832](https://github.com/moq-dev/moq/pull/3832))
- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- *(net)* [**breaking**] drive time and cache cleanup explicitly ([#3825](https://github.com/moq-dev/moq/pull/3825))
- *(quic)* [**breaking**] keep only the noq backend ([#3811](https://github.com/moq-dev/moq/pull/3811))
- *(tokio)* make API shapes type-safe ([#3816](https://github.com/moq-dev/moq/pull/3816))
- *(relay)* route auth through admissions ([#3800](https://github.com/moq-dev/moq/pull/3800))
- *(relay)* port the drills to moq-tokio and the closed-with-source semantics
- Merge origin/main into dev

### Breaking

- `serve` takes the node's `session::Registry`; `supervise` takes an optional `session::Registration` so a push can re-check the lease.
- `Auth::admit(request)` no longer takes byte counters; `Admission` no longer carries them; `supervise(session, lease, shutdown)` and `Lease::close(reason, bytes)` take the totals at close.
- Every session is admitted through a `moq_auth` lease: `--auth-url` asks an auth server per session event, `--auth-public` grants anonymous patterns, and exactly one must be set. `--auth-key`, `--auth-key-dir`, `--auth-public-api`, `--auth-domain`, `--auth-api`, `--auth-api-mode`, `--auth-mtls-tier`, and `--auth-tls-*` are gone, along with the `Cache-Control` driven cache and the unrestricted mTLS grant: a verified client certificate is reported in the request and admits what the server grants.
- `--auth-public` and its `-subscribe`/`-publish` forms take patterns (`anon/**`), not prefixes.
- Embedding: `Connection` holds a `Lease` per session and `supervise` follows it; `AuthToken` is built from a `moq_auth::Grant`; `MtlsPeer` carries the `PeerIdentity`.

### Added

- `session::{Registry, Filter}` and `Relay::sessions()`: live sessions on this node, listed at `GET /sessions` and nudged at `POST /sessions/revalidate` on the internal listener. A push is a re-check, not an authority.
- *(relay)* `ClusterOptions` so the origin is constructed with its cache settings
- `[cluster.lan] app` / `--cluster-lan-app` names the DNS-SD application the LAN mesh advertises under
- *(relay)* `Cluster::with_advertise` / `Cluster::with_connect` so a LAN mesh can advertise a generated certificate and pin it when dialing
- *(relay)* `/.cluster/<credential>` authenticates a LAN peer without `cluster.token`
- *(relay)* `Relay::with_web` / `Relay::with_internal` and borrowed handles (`cluster`, `auth`, `client`, `stats`, `shutdown`, `shutdown_trigger`, `web`, `internal`, `addr`) so an embedder mounts routes without taking the sockets
- *(relay)* `ShutdownTrigger` is `Clone`, and `Relay::run` returns once a trigger fired from an embedder's task has drained the sessions

### Changed

- `[cluster.lan] secret` is optional; without it the LAN mesh is open to anyone who can reach the listener
- `--cluster-lan` no longer requires `--cluster-node`; a generated certificate's fingerprint is advertised instead
- *(relay)* [**breaking**] `Relay` owns listeners, workers, and shutdown joins. Fields are private; destructuring and driving `serve` yourself can no longer drop a newly added socket owner. Clone the handles you need, mount routes, then call `run`.

### Fixed

- LAN mesh advertises an in-memory listener identity's fingerprint
- LAN mesh refuses a client/listener version set with no shared path-capable version

### Removed

- *(relay)* `Cluster::with_cache`; pass the cache to `Cluster::new` via `ClusterOptions`
- *(relay)* [**breaking**] public `Relay` fields (`server`, `workers`, `uring`, and the rest). Use the accessors and `run`.

## [0.14.18](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.17...moq-relay-v0.14.18) - 2026-09-17

### Other

- update Cargo.lock dependencies

## [0.14.17](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.16...moq-relay-v0.14.17) - 2026-09-13

### Added

- *(moq-net)* add moq-transport draft-21 (moqt-21) ([#3574](https://github.com/moq-dev/moq/pull/3574))

## [0.14.16](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.15...moq-relay-v0.14.16) - 2026-09-09

### Fixed

- *(relay)* stop the cache headroom governor with its pool ([#3487](https://github.com/moq-dev/moq/pull/3487))
- *(moq-native)* stop logging credentials in relay URLs and RTMP stream keys ([#3379](https://github.com/moq-dev/moq/pull/3379))

### Other

- *(relay)* drill cancellation, relay death, and republish over real QUIC ([#3525](https://github.com/moq-dev/moq/pull/3525))
- give each harness run its own directory, ports, and process groups ([#3509](https://github.com/moq-dev/moq/pull/3509))
- make the agent guides minimal and situational ([#3469](https://github.com/moq-dev/moq/pull/3469))
- *(quest)* plan the abort guard, an advisory quest gate, and what the echo-delay test already establishes ([#3466](https://github.com/moq-dev/moq/pull/3466))
- reorganize the site around what a reader can do ([#3426](https://github.com/moq-dev/moq/pull/3426))

## [0.14.15](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.14...moq-relay-v0.14.15) - 2026-09-02

### Other

- updated the following local packages: moq-net, moq-native, moq-stats

## [0.14.14](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.13...moq-relay-v0.14.14) - 2026-09-01

### Added

- *(moq-net)* add moq-transport draft-20 (moqt-20) ([#3255](https://github.com/moq-dev/moq/pull/3255))

### Other

- *(relay)* avoid WebSocket message copies ([#3277](https://github.com/moq-dev/moq/pull/3277))
- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.14.13](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.12...moq-relay-v0.14.13) - 2026-08-24

### Added

- *(moq-relay)* hand qmux the socket under a WebSocket upgrade ([#2963](https://github.com/moq-dev/moq/pull/2963))

### Fixed

- *(relay)* bound WebSocket sessions by their credential lifetime ([#2973](https://github.com/moq-dev/moq/pull/2973))

## [0.14.12](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.11...moq-relay-v0.14.12) - 2026-08-20

### Fixed

- *(relay)* redial reconfigured cluster peers ([#2874](https://github.com/moq-dev/moq/pull/2874))

### Other

- *(deps)* bump the cargo group with 7 updates ([#2888](https://github.com/moq-dev/moq/pull/2888))

## [0.14.11](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.10...moq-relay-v0.14.11) - 2026-08-14

### Fixed

- *(relay)* honor server version over WebSocket ([#2841](https://github.com/moq-dev/moq/pull/2841))
- *(net)* stop blocking connect on the initial announce set ([#2856](https://github.com/moq-dev/moq/pull/2856))

### Other

- reload custom root CAs without restart ([#2863](https://github.com/moq-dev/moq/pull/2863))

## [0.14.10](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.9...moq-relay-v0.14.10) - 2026-08-13

### Added

- *(bindings)* expose incoming request path and query ([#2738](https://github.com/moq-dev/moq/pull/2738))

## [0.14.9](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.8...moq-relay-v0.14.9) - 2026-08-07

### Fixed

- *(net)* keep UNKNOWN publishers announced across relay loops ([#2718](https://github.com/moq-dev/moq/pull/2718))

## [0.14.8](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.7...moq-relay-v0.14.8) - 2026-08-06

### Added

- *(moq-native)* classify, pace, and publish accept(2) failures ([#2687](https://github.com/moq-dev/moq/pull/2687))
- fail-fast retries: jittered backoff bounded by time, not error type ([#2647](https://github.com/moq-dev/moq/pull/2647))
- *(relay)* add Internal::serve(router) for embedders ([#2678](https://github.com/moq-dev/moq/pull/2678))

### Fixed

- *(net)* let the accepting side pick the retention window when the wire carries none ([#2657](https://github.com/moq-dev/moq/pull/2657))

## [0.14.7](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.6...moq-relay-v0.14.7) - 2026-08-05

### Added

- *(relay)* assemble the relay in `Relay::load` instead of `main` ([#2639](https://github.com/moq-dev/moq/pull/2639))

### Fixed

- *(relay)* fail the WebSocket handshake when no subprotocol matches ([#2625](https://github.com/moq-dev/moq/pull/2625))
- *(native)* bound Client::connect so a silent peer can't wedge reconnect ([#2622](https://github.com/moq-dev/moq/pull/2622))

### Other

- *(rs)* clean up pedantic clippy warnings ([#2621](https://github.com/moq-dev/moq/pull/2621))

## [0.14.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.5...moq-relay-v0.14.6) - 2026-08-03

### Fixed

- unbreak the libmoq release, and moq-relay's fresh-resolve build ([#2597](https://github.com/moq-dev/moq/pull/2597))
- *(native)* send the request path and query in the SETUP on every URI-less transport ([#2572](https://github.com/moq-dev/moq/pull/2572))

### Other

- *(deps)* bump the cargo group with 2 updates ([#2591](https://github.com/moq-dev/moq/pull/2591))

## [0.14.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.4...moq-relay-v0.14.5) - 2026-07-31

### Added

- *(relay)* expose internal nodes endpoint ([#2555](https://github.com/moq-dev/moq/pull/2555))

### Fixed

- *(relay)* restore the scheme on a gossip-advertised node URL ([#2563](https://github.com/moq-dev/moq/pull/2563))

## [0.14.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.3...moq-relay-v0.14.4) - 2026-07-27

### Other

- *(net)* replace the global LRU cache pool with per-track write-time eviction ([#2526](https://github.com/moq-dev/moq/pull/2526))

## [0.14.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.2...moq-relay-v0.14.3) - 2026-07-25

### Added

- *(relay)* add --cache-duration ceiling on cached group age ([#2494](https://github.com/moq-dev/moq/pull/2494))

### Other

- *(relay)* restore env vars and serialize them on one lock ([#2499](https://github.com/moq-dev/moq/pull/2499))

## [0.14.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.1...moq-relay-v0.14.2) - 2026-07-24

### Added

- *(native)* expose a qlog feature on moq-relay and moq-cli ([#2470](https://github.com/moq-dev/moq/pull/2470))
- *(moq-net)* linger a broadcast across an ungraceful source loss ([#2469](https://github.com/moq-dev/moq/pull/2469))

### Fixed

- *(relay)* keep-alive the server side of a WebSocket session ([#2471](https://github.com/moq-dev/moq/pull/2471))

## [0.14.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.14.0...moq-relay-v0.14.1) - 2026-07-23

### Added

- *(native)* capture qlog traces on the quinn, quiche, and noq backends ([#2451](https://github.com/moq-dev/moq/pull/2451))

### Other

- *(rust)* pin the toolchain and correct the MSRV claims ([#2462](https://github.com/moq-dev/moq/pull/2462))

## [0.14.0](https://github.com/moq-dev/moq/compare/moq-relay-v0.13.7...moq-relay-v0.14.0) - 2026-07-22

### Added

- *(moq-native)* expose a congestion control knob on every QUIC backend ([#2432](https://github.com/moq-dev/moq/pull/2432))
- *(stats)* count datagrams in the model layer ([#2430](https://github.com/moq-dev/moq/pull/2430))
- *(net)* route by cumulative cost on lite-06 announcements ([#2424](https://github.com/moq-dev/moq/pull/2424))
- *(net)* [**breaking**] accept an empty PATH and default it to "" across protocols ([#2414](https://github.com/moq-dev/moq/pull/2414))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- *(stats)* [**breaking**] collect traffic counters in the model layer ([#2427](https://github.com/moq-dev/moq/pull/2427))
- Merge branch 'main' into dev
- *(stats)* [**breaking**] remove internal tier defaults ([#2411](https://github.com/moq-dev/moq/pull/2411))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- Merge branch 'main' into dev

## [0.13.7](https://github.com/moq-dev/moq/compare/moq-relay-v0.13.6...moq-relay-v0.13.7) - 2026-07-18

### Fixed

- *(relay)* avoid websocket teardown panic ([#2390](https://github.com/moq-dev/moq/pull/2390))

## [0.13.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.13.5...moq-relay-v0.13.6) - 2026-07-16

### Other

- update Cargo.toml dependencies

## [0.13.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.13.4...moq-relay-v0.13.5) - 2026-07-15

### Other

- update Cargo.lock dependencies

## [0.13.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.13.3...moq-relay-v0.13.4) - 2026-07-12

### Added

- *(moq-native)* add quic::Client/quic::Server transport config ([#2161](https://github.com/moq-dev/moq/pull/2161))

### Other

- expose a Prometheus /metrics endpoint for node traffic ([#2172](https://github.com/moq-dev/moq/pull/2172))

## [0.13.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.13.2...moq-relay-v0.13.3) - 2026-07-09

### Added

- *(moq-net,js/net)* add moq-transport draft-19 (moqt-19) ([#2106](https://github.com/moq-dev/moq/pull/2106))

## [0.13.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.13.1...moq-relay-v0.13.2) - 2026-07-05

### Other

- update Cargo.toml dependencies

## [0.13.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.13.0...moq-relay-v0.13.1) - 2026-07-04

### Added

- *(moq-net)* moq-lite-05 SETUP message + PATH parameter ([#1954](https://github.com/moq-dev/moq/pull/1954))

### Other

- check token root against the connection path, route to the pid alias ([#2079](https://github.com/moq-dev/moq/pull/2079))
- [codex] Future-proof moq-net metadata structs ([#2046](https://github.com/moq-dev/moq/pull/2046))
- Fold the internal listener into --server-bind (one authenticated accept path) ([#1974](https://github.com/moq-dev/moq/pull/1974))
- *(rs)* upgrade reqwest 0.12 -> 0.13 across the workspace ([#1972](https://github.com/moq-dev/moq/pull/1972))

## [0.13.0](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.13...moq-relay-v0.13.0) - 2026-06-30

### Added

- *(moq-relay)* reuse client TLS for outbound auth HTTP; make --client-tls-* flags consistent ([#1901](https://github.com/moq-dev/moq/pull/1901))

### Other

- *(deps)* bump the cargo group across 1 directory with 18 updates ([#1942](https://github.com/moq-dev/moq/pull/1942))
- [codex] support relay HTTPS cert arrays ([#1932](https://github.com/moq-dev/moq/pull/1932))
- [codex] Backport relay web embedding ([#1930](https://github.com/moq-dev/moq/pull/1930))

## [0.12.13](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.12...moq-relay-v0.12.13) - 2026-06-23

### Added

- *(relay)* unauthenticated internal listener over qmux (tcp:// + unix://) ([#1810](https://github.com/moq-dev/moq/pull/1810))

### Fixed

- *(moq-relay)* serve the WebSocket fallback at the root path ([#1883](https://github.com/moq-dev/moq/pull/1883))

### Other

- split CLAUDE.md into per-directory guides ([#1846](https://github.com/moq-dev/moq/pull/1846))

## [0.12.12](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.11...moq-relay-v0.12.12) - 2026-06-19

### Added

- *(relay)* close sessions when the token/cert expires ([#1789](https://github.com/moq-dev/moq/pull/1789))
- *(relay)* add --cluster-id to set a fixed origin id ([#1786](https://github.com/moq-dev/moq/pull/1786))

## [0.12.11](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.10...moq-relay-v0.12.11) - 2026-06-17

### Fixed

- *(moq-relay,moq-native)* stop the cert-reload busy loop, then dedupe FileWatcher ([#1773](https://github.com/moq-dev/moq/pull/1773))

### Other

- release ([#1676](https://github.com/moq-dev/moq/pull/1676))

## [0.12.10](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.9...moq-relay-v0.12.10) - 2026-06-16

### Added

- *(moq-relay)* make /health a plain liveness probe, drop sysinfo ([#1746](https://github.com/moq-dev/moq/pull/1746))
- *(moq-native)* add --tls-system-roots to trust custom and system roots together ([#1711](https://github.com/moq-dev/moq/pull/1711))
- *(moq-relay)* accept a full URL for cluster.connect ([#1705](https://github.com/moq-dev/moq/pull/1705))

### Fixed

- *(moq-net)* don't tear down session on unauthorized announce-interest ([#1717](https://github.com/moq-dev/moq/pull/1717))

### Other

- Windows support: dual-stack IPv4/IPv6 sockets, setup.bat, and `just dev` ([#1732](https://github.com/moq-dev/moq/pull/1732))

### Removed

- *(moq-relay)* reduce `/health` to a plain liveness probe; drop the `--web-health-*` host overload thresholds and the `sysinfo` dependency ([#1746](https://github.com/moq-dev/moq/pull/1746))

## [0.12.9](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.8...moq-relay-v0.12.9) - 2026-06-10

### Added

- *(moq-relay)* reload TLS certs on filesystem change instead of SIGUSR1 ([#1630](https://github.com/moq-dev/moq/pull/1630))

### Fixed

- *(moq-relay)* fail closed when mTLS alias resolution hits an API error ([#1663](https://github.com/moq-dev/moq/pull/1663))
- *(moq-relay)* classify malformed auth-API JSON as an upstream 502

### Other

- Revert accidental commit 24d25604 (moq-native connect/reconnect refactor)
- *(moq-native)* migrate from anyhow to thiserror ([#1651](https://github.com/moq-dev/moq/pull/1651))

## [0.12.8](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.7...moq-relay-v0.12.8) - 2026-06-03

### Fixed

- *(infra)* serve the apt keyring dearmored, rename to moq-keyring.gpg ([#1611](https://github.com/moq-dev/moq/pull/1611))

## [0.12.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.5...moq-relay-v0.12.6) - 2026-06-02

### Other

- unified --auth-api (one call returns key + public + alias) ([#1581](https://github.com/moq-dev/moq/pull/1581))

## [0.12.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.4...moq-relay-v0.12.5) - 2026-06-01

### Other

- count connected sessions per auth root for billing ([#1574](https://github.com/moq-dev/moq/pull/1574))
- simplify cluster-connect-api polling onto the HTTP cache ([#1572](https://github.com/moq-dev/moq/pull/1572))
- add --cluster-connect-api and split cluster identity from gossip ([#1571](https://github.com/moq-dev/moq/pull/1571))
- dedup mesh dials with a URL-order tiebreaker ([#1569](https://github.com/moq-dev/moq/pull/1569))

## [0.12.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.3...moq-relay-v0.12.4) - 2026-05-30

### Other

- route Android logs to logcat ([#1541](https://github.com/moq-dev/moq/pull/1541))

## [0.12.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.1...moq-relay-v0.12.3) - 2026-05-30

### Fixed

- *(changelog)* repair malformed CHANGELOGs blocking release-plz ([#1511](https://github.com/moq-dev/moq/pull/1511))

### Other

- retain entries by liveness instead of a tick retention window ([#1548](https://github.com/moq-dev/moq/pull/1548))
- *(stats)* take a StatsConfig value type in Stats::new ([#1537](https://github.com/moq-dev/moq/pull/1537))
- scope mTLS grants to the connection URL path ([#1535](https://github.com/moq-dev/moq/pull/1535))
- *(stats)* aggregate per-node into a single gzipped broadcast ([#1517](https://github.com/moq-dev/moq/pull/1517))
- stop downgrading WebSocket clients to moq-lite-02 ([#1523](https://github.com/moq-dev/moq/pull/1523))
- restore gossip-style cluster discovery via --cluster-mesh ([#1504](https://github.com/moq-dev/moq/pull/1504))
- advertise QUIC preferred_address in the server config ([#1512](https://github.com/moq-dev/moq/pull/1512))
- release ([#1493](https://github.com/moq-dev/moq/pull/1493))

## [0.12.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.12.0...moq-relay-v0.12.1) - 2026-05-25

### Other

- release ([#1475](https://github.com/moq-dev/moq/pull/1475))
- *(stats)* fix TOML stats config silently clobbered by clap update_from ([#1491](https://github.com/moq-dev/moq/pull/1491))
- *(stats)* allow multi-segment --stats-node values; move cargo-deny to ci ([#1489](https://github.com/moq-dev/moq/pull/1489))

## [0.12.0](https://github.com/moq-dev/moq/compare/moq-relay-v0.11.5...moq-relay-v0.12.0) - 2026-05-23

### Other

- Add stats via MoQ broadcasts ([#1442](https://github.com/moq-dev/moq/pull/1442))

## [0.11.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.11.4...moq-relay-v0.11.5) - 2026-05-21

### Other

- Add audio encoder reconfiguration ([#1362](https://github.com/moq-dev/moq/pull/1362))

## [0.11.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.11.3...moq-relay-v0.11.4) - 2026-05-20

### Other

- rename moq-lite package to moq-net ([#1428](https://github.com/moq-dev/moq/pull/1428))

## [0.11.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.11.1...moq-relay-v0.11.2) - 2026-05-18

### Other

- tolerate Ended for unknown paths ([#1423](https://github.com/moq-dev/moq/pull/1423))

## [0.11.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.11.0...moq-relay-v0.11.1) - 2026-05-18

### Other

- enforce cluster loop detection on announce ([#1420](https://github.com/moq-dev/moq/pull/1420))

## [0.11.0](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.25...moq-relay-v0.11.0) - 2026-05-07

### Fixed

- *(config)* accept single string or array for TOML list fields ([#1377](https://github.com/moq-dev/moq/pull/1377))

### Other

- tighten public API surface and remove deprecated methods ([#1378](https://github.com/moq-dev/moq/pull/1378))
- Revert moq-lite FETCH/Subscription API changes ([#1372](https://github.com/moq-dev/moq/pull/1372))
- add fetch_group API + TrackDynamic ([#1357](https://github.com/moq-dev/moq/pull/1357))
- authenticate HTTPS callers via the cluster mTLS CA ([#1350](https://github.com/moq-dev/moq/pull/1350))
- relocate jemalloc helper; wire it into moq-boy ([#1360](https://github.com/moq-dev/moq/pull/1360))
- backport Subscription model API for FETCH readiness ([#1348](https://github.com/moq-dev/moq/pull/1348))
- add subdomain-based slug routing for customer isolation ([#1343](https://github.com/moq-dev/moq/pull/1343))
- add OriginConsumer::wait_for_broadcast; deprecate consume_broadcast ([#1340](https://github.com/moq-dev/moq/pull/1340))
- hop-based clustering ([#1322](https://github.com/moq-dev/moq/pull/1322))

## [0.10.25](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.24...moq-relay-v0.10.25) - 2026-04-20

### Other

- update Cargo.lock dependencies

## [0.10.24](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.23...moq-relay-v0.10.24) - 2026-04-19

### Other

- resolve DNS hostnames in --server-bind ([#1332](https://github.com/moq-dev/moq/pull/1332))
- Update fly.toml to use the hosted docker image ([#1331](https://github.com/moq-dev/moq/pull/1331))
- Add README files for Rust crates ([#1284](https://github.com/moq-dev/moq/pull/1284))
- Clarify group delivery semantics with recv_group and next_group_ordered ([#1324](https://github.com/moq-dev/moq/pull/1324))

## [0.10.23](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.22...moq-relay-v0.10.23) - 2026-04-17

### Other

- update Cargo.lock dependencies

## [0.10.20](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.19...moq-relay-v0.10.20) - 2026-04-15

### Other

- Add mTLS support for moq-relay ([#1299](https://github.com/moq-dev/moq/pull/1299))

## [0.10.19](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.18...moq-relay-v0.10.19) - 2026-04-11

### Other

- update Cargo.lock dependencies

## [0.10.18](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.17...moq-relay-v0.10.18) - 2026-04-09

### Fixed

- *(moq-relay)* allow connecting to parent of token root ([#1247](https://github.com/moq-dev/moq/pull/1247))

### Other

- Fix lychee CI link checker failures ([#1269](https://github.com/moq-dev/moq/pull/1269))
- Support multiple announce prefixes in MOQ subscriber ([#1249](https://github.com/moq-dev/moq/pull/1249))

## [0.10.16](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.15...moq-relay-v0.10.16) - 2026-04-07

### Other

- Replace guest access with programmatic public access config ([#1233](https://github.com/moq-dev/moq/pull/1233))
- Switch Docker images from kixelated/ to moqdev/ ([#1234](https://github.com/moq-dev/moq/pull/1234))

## [0.10.15](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.14...moq-relay-v0.10.15) - 2026-04-07

### Fixed

- pass null pointer for jemalloc prof.dump ([#1227](https://github.com/moq-dev/moq/pull/1227))

## [0.10.14](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.12...moq-relay-v0.10.14) - 2026-04-03

### Added

- *(moq-relay)* on-demand key resolution via --auth-keys ([#1188](https://github.com/moq-dev/moq/pull/1188))
- key-based public access for anonymous subscribe/publish ([#1180](https://github.com/moq-dev/moq/pull/1180))

### Other

- Add --version flag to all CLI tools ([#1203](https://github.com/moq-dev/moq/pull/1203))
- Rename dev/ to demo/, split moq-boy into rs/ and js/ ([#1204](https://github.com/moq-dev/moq/pull/1204))
- release ([#1174](https://github.com/moq-dev/moq/pull/1174))
- Add jemalloc heap profiling to moq-relay ([#1194](https://github.com/moq-dev/moq/pull/1194))
- Add Markdown linting with remark configuration ([#1183](https://github.com/moq-dev/moq/pull/1183))
- Add moq-relay release workflow and Nix cache configuration ([#1178](https://github.com/moq-dev/moq/pull/1178))
- Update dependencies including breaking changes ([#1175](https://github.com/moq-dev/moq/pull/1175))
- release ([#1168](https://github.com/moq-dev/moq/pull/1168))
- Drone demo: real-time 2D game with physics ([#1171](https://github.com/moq-dev/moq/pull/1171))

## [0.10.13](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.12...moq-relay-v0.10.13) - 2026-04-03

### Added

- *(moq-relay)* on-demand key resolution via --auth-keys ([#1188](https://github.com/moq-dev/moq/pull/1188))
- key-based public access for anonymous subscribe/publish ([#1180](https://github.com/moq-dev/moq/pull/1180))

### Other

- Add jemalloc heap profiling to moq-relay ([#1194](https://github.com/moq-dev/moq/pull/1194))
- Add Markdown linting with remark configuration ([#1183](https://github.com/moq-dev/moq/pull/1183))
- Add moq-relay release workflow and Nix cache configuration ([#1178](https://github.com/moq-dev/moq/pull/1178))
- Update dependencies including breaking changes ([#1175](https://github.com/moq-dev/moq/pull/1175))
- release ([#1168](https://github.com/moq-dev/moq/pull/1168))
- Drone demo: real-time 2D game with physics ([#1171](https://github.com/moq-dev/moq/pull/1171))

## [0.10.12](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.11...moq-relay-v0.10.12) - 2026-03-26

### Added

- expose moq-relay as library ([#1121](https://github.com/moq-dev/moq/pull/1121))

## [0.10.11](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.10...moq-relay-v0.10.11) - 2026-03-25

### Other

- Revert next_group to recv_group rename ([#1137](https://github.com/moq-dev/moq/pull/1137))
- Fix non-US relay cluster connectivity and improve monitoring ([#1130](https://github.com/moq-dev/moq/pull/1130))
- Rename next_group to recv_group for clarity ([#1135](https://github.com/moq-dev/moq/pull/1135))

## [0.10.10](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.9...moq-relay-v0.10.10) - 2026-03-18

### Other

- Bump @moq/qmux to 0.0.4

## [0.10.9](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.8...moq-relay-v0.10.9) - 2026-03-16

### Other

- update Cargo.toml dependencies

## [0.10.8](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.7...moq-relay-v0.10.8) - 2026-03-13

### Other

- Switch to qmux with ALPN negotiation and TLS 1.2 ([#1096](https://github.com/moq-dev/moq/pull/1096))
- Uniffi async objects ([#1071](https://github.com/moq-dev/moq/pull/1071))
- Switch from web-transport-ws to qmux ([#1089](https://github.com/moq-dev/moq/pull/1089))
- Set MSRV to 1.85 (edition 2024) ([#1083](https://github.com/moq-dev/moq/pull/1083))
- Add WebSocket server support to moq-native ([#1072](https://github.com/moq-dev/moq/pull/1072))
- Log transport and version in relay connection ([#1052](https://github.com/moq-dev/moq/pull/1052))

## [0.10.7](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.6...moq-relay-v0.10.7) - 2026-03-03

### Other

- release ([#1039](https://github.com/moq-dev/moq/pull/1039))
- Tweak the API to revert some breaking changes. ([#1036](https://github.com/moq-dev/moq/pull/1036))
- Replace tokio::sync::watch with custom Producer/Subscriber ([#996](https://github.com/moq-dev/moq/pull/996))
- Increase MAX_STREAMS default and make it configurable ([#955](https://github.com/moq-dev/moq/pull/955))

## [0.10.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.5...moq-relay-v0.10.6) - 2026-02-12

### Other

- (AI) Add support for quiche to moq-native ([#928](https://github.com/moq-dev/moq/pull/928))

## [0.10.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.4...moq-relay-v0.10.5) - 2026-02-09

### Other

- Announce cluster nodes via query param instead ([#923](https://github.com/moq-dev/moq/pull/923))
- Revert ipv4 and fix tls.disable-verify in TOML ([#918](https://github.com/moq-dev/moq/pull/918))
- Allow a public path in addition to a key. ([#917](https://github.com/moq-dev/moq/pull/917))
- Make iroh config optional. ([#916](https://github.com/moq-dev/moq/pull/916))
- Fix origin announcement to use primary connection in cluster ([#911](https://github.com/moq-dev/moq/pull/911))

## [0.10.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.3...moq-relay-v0.10.4) - 2026-02-03

### Other

- Add support for multiple groups, and fetching them ([#877](https://github.com/moq-dev/moq/pull/877))
- Tweak a few small things the AI merge missed. ([#876](https://github.com/moq-dev/moq/pull/876))
- Remove Produce struct and simplify API ([#875](https://github.com/moq-dev/moq/pull/875))
- Skip jwt query param when no token configured ([#873](https://github.com/moq-dev/moq/pull/873))

## [0.10.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.2...moq-relay-v0.10.3) - 2026-01-24

### Other

- Add a builder pattern for constructing clients/servers ([#862](https://github.com/moq-dev/moq/pull/862))
- JWK sets ([#809](https://github.com/moq-dev/moq/pull/809))
- simplify match statements using let-else syntax ([#840](https://github.com/moq-dev/moq/pull/840))
- upgrade to Rust edition 2024 ([#838](https://github.com/moq-dev/moq/pull/838))

## [0.10.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.1...moq-relay-v0.10.2) - 2026-01-10

### Added

- iroh support ([#794](https://github.com/moq-dev/moq/pull/794))

### Other

- support WebSocket fallback for clients ([#812](https://github.com/moq-dev/moq/pull/812))
- Include sd-notify only on unix ([#807](https://github.com/moq-dev/moq/pull/807))
- Fix a rustls panic causing the HTTPS server to not work. ([#804](https://github.com/moq-dev/moq/pull/804))
- Certificate reloading ([#774](https://github.com/moq-dev/moq/pull/774))

## [0.10.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.10.0...moq-relay-v0.10.1) - 2025-12-19

### Other

- update Cargo.lock dependencies

## [0.10.0](https://github.com/moq-dev/moq/compare/moq-relay-v0.9.6...moq-relay-v0.10.0) - 2025-11-26

### Other

- update Cargo.toml dependencies

## [0.9.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.9.5...moq-relay-v0.9.6) - 2025-10-28

### Other

- Fix cluster prefix removal. ([#642](https://github.com/moq-dev/moq/pull/642))

## [0.9.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.9.4...moq-relay-v0.9.5) - 2025-10-25

### Other

- Fix an arg collision with --tls-root and --cluster-root ([#637](https://github.com/moq-dev/moq/pull/637))
- Also rename back to --cluster-root ([#636](https://github.com/moq-dev/moq/pull/636))
- Add systemd notify support ([#634](https://github.com/moq-dev/moq/pull/634))
- rename --cluster-advertise back to --cluster-node ([#633](https://github.com/moq-dev/moq/pull/633))

## [0.9.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.9.3...moq-relay-v0.9.4) - 2025-10-18

### Other

- Use MaybeSend and MaybeSync for WASM compatibility ([#615](https://github.com/moq-dev/moq/pull/615))

## [0.9.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.9.2...moq-relay-v0.9.3) - 2025-09-05

### Added

- *(moq-native)* support raw QUIC sessions with `moql://` URLs ([#578](https://github.com/moq-dev/moq/pull/578))

### Other

- Fix the web debug endpoints. ([#579](https://github.com/moq-dev/moq/pull/579))

## [0.9.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.9.1...moq-relay-v0.9.2) - 2025-09-04

### Other

- update Cargo.lock dependencies

## [0.8.10](https://github.com/moq-dev/moq/compare/moq-relay-v0.8.9...moq-relay-v0.8.10) - 2025-09-04

### Other

- Add WebSocket fallback support ([#570](https://github.com/moq-dev/moq/pull/570))

## [0.8.9](https://github.com/moq-dev/moq/compare/moq-relay-v0.8.8...moq-relay-v0.8.9) - 2025-08-21

### Other

- Fix clustering. ([#546](https://github.com/moq-dev/moq/pull/546))
- moq.dev ([#538](https://github.com/moq-dev/moq/pull/538))

## [0.8.8](https://github.com/moq-dev/moq/compare/moq-relay-v0.8.7...moq-relay-v0.8.8) - 2025-08-12

### Other

- Support an array of authorized paths ([#536](https://github.com/moq-dev/moq/pull/536))
- Revamp the Producer/Consumer API for moq_lite ([#516](https://github.com/moq-dev/moq/pull/516))
- Another simpler fix for now-or-never ([#526](https://github.com/moq-dev/moq/pull/526))
- Less verbose errors, using % instead of ? ([#521](https://github.com/moq-dev/moq/pull/521))

## [0.8.7](https://github.com/moq-dev/moq/compare/moq-relay-v0.8.6...moq-relay-v0.8.7) - 2025-07-31

### Other

- Update moq-lite dependency to v0.6.1

## [0.8.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.8.5...moq-relay-v0.8.6) - 2025-07-31

### Other

- Fix paths so they're relative to the root, not root + role. ([#508](https://github.com/moq-dev/moq/pull/508))

## [0.8.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.8.2...moq-relay-v0.8.3) - 2025-07-22

### Other

- Create a type-safe Path wrapper for Javascript ([#487](https://github.com/moq-dev/moq/pull/487))
- Use Nix to build Docker images, supporting environment variables instead of TOML ([#486](https://github.com/moq-dev/moq/pull/486))
- Reject WebTransport connections early ([#479](https://github.com/moq-dev/moq/pull/479))
- Improve authentication, adding tests and documentation ([#476](https://github.com/moq-dev/moq/pull/476))
- Use JWT tokens for local development. ([#477](https://github.com/moq-dev/moq/pull/477))

## [0.7.8](https://github.com/moq-dev/moq/compare/moq-relay-v0.7.7...moq-relay-v0.7.8) - 2025-07-19

### Other

- Revamp connection URLs, broadcast paths, and origins ([#472](https://github.com/moq-dev/moq/pull/472))
- Fix hanging sessions for unauthorized connections ([#470](https://github.com/moq-dev/moq/pull/470))

## [0.7.7](https://github.com/moq-dev/moq/compare/moq-relay-v0.7.6...moq-relay-v0.7.7) - 2025-07-16

### Other

- Remove hang-wasm and fix some minor things. ([#465](https://github.com/moq-dev/moq/pull/465))
- Use the usual name for tokens, CLAIMS. ([#455](https://github.com/moq-dev/moq/pull/455))

## [0.7.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.7.5...moq-relay-v0.7.6) - 2025-06-29

### Other

- Revamp auth one last time... for now. ([#453](https://github.com/moq-dev/moq/pull/453))
- Revampt some JWT stuff. ([#451](https://github.com/moq-dev/moq/pull/451))

## [0.7.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.7.4...moq-relay-v0.7.5) - 2025-06-25

### Other

- Fix clustering, probably. ([#441](https://github.com/moq-dev/moq/pull/441))

## [0.7.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.7.3...moq-relay-v0.7.4) - 2025-06-20

### Other

- Fix misc bugs ([#430](https://github.com/moq-dev/moq/pull/430))
- JS signals revamp ([#429](https://github.com/moq-dev/moq/pull/429))
- Add eslint for some more linting checks. ([#427](https://github.com/moq-dev/moq/pull/427))

## [0.7.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.7.2...moq-relay-v0.7.3) - 2025-06-16

### Other

- Fix auth ([#425](https://github.com/moq-dev/moq/pull/425))

## [0.7.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.7.1...moq-relay-v0.7.2) - 2025-06-16

### Other

- Minor changes. ([#409](https://github.com/moq-dev/moq/pull/409))
- Small fixes discovered when trying to run moq.dev ([#407](https://github.com/moq-dev/moq/pull/407))

## [0.7.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.7.0...moq-relay-v0.7.1) - 2025-06-03

### Other

- Add support for authentication tokens ([#399](https://github.com/moq-dev/moq/pull/399))
- Revamp origin/announced ([#390](https://github.com/moq-dev/moq/pull/390))

## [0.6.24](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.23...moq-relay-v0.6.24) - 2025-03-09

### Other

- update Cargo.lock dependencies

## [0.6.23](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.22...moq-relay-v0.6.23) - 2025-03-01

### Other

- Smarter /announced prefix matching. ([#344](https://github.com/moq-dev/moq/pull/344))
- Use string paths instead of arrays. (#330)
- Oops fix main. ([#343](https://github.com/moq-dev/moq/pull/343))
- Make a crude HTTP endpoint. ([#339](https://github.com/moq-dev/moq/pull/339))

## [0.6.22](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.21...moq-relay-v0.6.22) - 2025-02-13

### Other

- Have moq-native return web_transport_quinn. ([#331](https://github.com/moq-dev/moq/pull/331))

## [0.6.21](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.20...moq-relay-v0.6.21) - 2025-01-30

### Other

- update Cargo.toml dependencies

## [0.6.20](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.19...moq-relay-v0.6.20) - 2025-01-24

### Other

- Add initial <moq-meet> element ([#302](https://github.com/moq-dev/moq/pull/302))

## [0.6.18](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.17...moq-relay-v0.6.18) - 2025-01-16

### Other

- Retry connections to cluster nodes ([#290](https://github.com/moq-dev/moq/pull/290))
- Support fetching fingerprint via native clients. ([#286](https://github.com/moq-dev/moq/pull/286))
- Initial WASM contribute ([#283](https://github.com/moq-dev/moq/pull/283))

## [0.6.17](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.16...moq-relay-v0.6.17) - 2025-01-13

### Other

- Revert some questionable changes. ([#281](https://github.com/moq-dev/moq/pull/281))

## [0.6.16](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.15...moq-relay-v0.6.16) - 2025-01-13

### Other

- Fix clustering. ([#280](https://github.com/moq-dev/moq/pull/280))

## [0.6.15](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.14...moq-relay-v0.6.15) - 2024-12-24

### Added

- request for the fingerprint anytime an http url is passed (#272)

## [0.6.14](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.13...moq-relay-v0.6.14) - 2024-12-12

### Other

- updated the following local packages: moq-transfork

## [0.6.13](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.12...moq-relay-v0.6.13) - 2024-12-11

### Other

- update Cargo.lock dependencies

## [0.6.12](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.11...moq-relay-v0.6.12) - 2024-12-04

### Other

- Add support for immediate 404s ([#241](https://github.com/moq-dev/moq/pull/241))
- Some more logging around announcements. ([#245](https://github.com/moq-dev/moq/pull/245))

## [0.6.11](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.10...moq-relay-v0.6.11) - 2024-11-26

### Other

- Karp cleanup and URL reshuffling ([#239](https://github.com/moq-dev/moq/pull/239))

## [0.6.10](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.9...moq-relay-v0.6.10) - 2024-11-23

### Other

- Simplify and add tests for Announced. ([#234](https://github.com/moq-dev/moq/pull/234))

## [0.6.9](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.8...moq-relay-v0.6.9) - 2024-11-10

### Other

- update Cargo.lock dependencies

## [0.6.8](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.7...moq-relay-v0.6.8) - 2024-11-07

### Other

- Auto upgrade dependencies with release-plz ([#224](https://github.com/moq-dev/moq/pull/224))

## [0.6.7](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.6...moq-relay-v0.6.7) - 2024-10-28

### Other

- update Cargo.lock dependencies

## [0.6.6](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.5...moq-relay-v0.6.6) - 2024-10-28

### Other

- update Cargo.lock dependencies

## [0.6.5](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.4...moq-relay-v0.6.5) - 2024-10-28

### Other

- update Cargo.lock dependencies

## [0.6.4](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.3...moq-relay-v0.6.4) - 2024-10-27

### Other

- Remove broadcasts from moq-transfork; tracks have a path instead ([#204](https://github.com/moq-dev/moq/pull/204))
- Use a path instead of name for Broadcasts ([#200](https://github.com/moq-dev/moq/pull/200))

## [0.6.3](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.2...moq-relay-v0.6.3) - 2024-10-18

### Other

- Fix the invalid prefix error. ([#197](https://github.com/moq-dev/moq/pull/197))

## [0.6.2](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.1...moq-relay-v0.6.2) - 2024-10-14

### Other

- Actually fix it again lul.
- Support regular root nodes. ([#194](https://github.com/moq-dev/moq/pull/194))
- Bump moq-native
- Transfork - Full rewrite  ([#191](https://github.com/moq-dev/moq/pull/191))

## [0.6.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.6.0...moq-relay-v0.6.1) - 2024-10-01

### Other

- update Cargo.lock dependencies

## [0.5.1](https://github.com/moq-dev/moq/compare/moq-relay-v0.5.0...moq-relay-v0.5.1) - 2024-07-24

### Other
- update Cargo.lock dependencies
