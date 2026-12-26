# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-uring-v0.22.6...moq-uring-v0.22.7) - 2026-12-26

### Added

- *(kuic,net)* give up stream and datagram data that would arrive past its deadline ([#13507](https://github.com/moq-dev/moq/pull/13507))
- *(moq-uring)* one UDP port for QUIC, WebRTC, and SRT on io_uring ([#13565](https://github.com/moq-dev/moq/pull/13565))
- *(shaper)* size sockets like the relay's and count their drops ([#13391](https://github.com/moq-dev/moq/pull/13391))
- *(quic)* send Retry under load on public listeners ([#12830](https://github.com/moq-dev/moq/pull/12830))

### Fixed

- *(tokio,relay,uring)* reject URL smuggling through Host and CONNECT ([#14182](https://github.com/moq-dev/moq/pull/14182))
- *(uring)* report a reset or malformed CONNECT stream as an error ([#14166](https://github.com/moq-dev/moq/pull/14166))
- *(net)* drain the HTTP/3 critical streams instead of pausing them ([#13696](https://github.com/moq-dev/moq/pull/13696))
- *(net)* keep transport::web::Recv compatible with published 0.22.5 implementors ([#13676](https://github.com/moq-dev/moq/pull/13676))
- *(kuic)* evict only paused streams over unread data, and drain paced streams ([#13479](https://github.com/moq-dev/moq/pull/13479))
- *(kuic)* charge the send window for the memory it holds ([#13330](https://github.com/moq-dev/moq/pull/13330))
- *(kuic)* hold a stream slot until all its state is gone ([#13355](https://github.com/moq-dev/moq/pull/13355))
- *(net,tokio,uring)* bound WebTransport stream sorting and end a session the peer closed ([#13203](https://github.com/moq-dev/moq/pull/13203))
- *(kuic)* free a closed connection's buffers and bound its closing period ([#13299](https://github.com/moq-dev/moq/pull/13299))
- *(kuic)* pace split Initial flights through handshake retries ([#12715](https://github.com/moq-dev/moq/pull/12715))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(transport)* run one contract over every transport backend ([#13921](https://github.com/moq-dev/moq/pull/13921))
- *(kuic,net)* hold stream and datagram deadlines for a later cut ([#13759](https://github.com/moq-dev/moq/pull/13759))
- *(uring)* pace the flood that must not exhaust the receive pool ([#13715](https://github.com/moq-dev/moq/pull/13715))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-uring-v0.22.5...moq-uring-v0.22.6) - 2026-12-24

### Fixed

- fixup! fix(kuic): evict only paused streams over unread data, and drain paced streams (backport #13479)
- *(kuic)* evict only paused streams over unread data, and drain paced streams (backport #13479)

### Other

- Merge remote-tracking branch 'origin/release' into t3/backport-release-fixes

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-uring-v0.22.4...moq-uring-v0.22.5) - 2026-12-24

### Fixed

- *(net,tokio,uring)* bound WebTransport stream sorting and end a session the peer closed (backport #13203)
- *(quic)* bound a public listener's handshakes, with a Retry past the bound (backport #12830)

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-uring-v0.22.3...moq-uring-v0.22.4) - 2026-12-20

### Added

- `quic::Connection::set_congestion` swaps a live connection's congestion controller, and a QUIC session offers moq-net a probe target according to the controller running it at the time.

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-uring-v0.22.2...moq-uring-v0.22.3) - 2026-12-13

### Other

- updated the following local packages: moq-net, kuic

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-uring-v0.22.1...moq-uring-v0.22.2) - 2026-12-11

### Other

- update Cargo.lock dependencies

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-uring-v0.22.0...moq-uring-v0.22.1) - 2026-12-08

### Other

- update Cargo.lock dependencies

## [0.0.26](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.25...moq-uring-v0.0.26) - 2026-11-23

### Other

- updated the following local packages: moq-net

## [0.0.25](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.24...moq-uring-v0.0.25) - 2026-11-11

### Other

- updated the following local packages: moq-net

## [0.0.24](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.23...moq-uring-v0.0.24) - 2026-11-08

### Other

- updated the following local packages: moq-net

## [0.0.23](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.22...moq-uring-v0.0.23) - 2026-11-05

### Other

- updated the following local packages: moq-net

## [0.0.22](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.21...moq-uring-v0.0.22) - 2026-11-03

### Fixed

- require redacting web-transport-proto and redact moq-uring CONNECT Debug

### Other

- Merge remote-tracking branch 'origin/release' into iter/log-secrets-release

## [0.0.21](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.20...moq-uring-v0.0.21) - 2026-11-03

### Other

- updated the following local packages: kio, moq-net

## [0.0.20](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.19...moq-uring-v0.0.20) - 2026-10-30

### Other

- updated the following local packages: moq-net

## [0.0.19](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.18...moq-uring-v0.0.19) - 2026-10-28

### Other

- updated the following local packages: moq-net

## [0.0.18](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.17...moq-uring-v0.0.18) - 2026-10-22

### Other

- backport main's benchmarks to release for before/after runs

## [0.0.17](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.16...moq-uring-v0.0.17) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.0.16](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.15...moq-uring-v0.0.16) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.0.15](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.14...moq-uring-v0.0.15) - 2026-10-14

### Other

- updated the following local packages: moq-net

## [0.0.14](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.13...moq-uring-v0.0.14) - 2026-10-13

### Other

- updated the following local packages: moq-net

## [0.0.13](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.12...moq-uring-v0.0.13) - 2026-10-11

### Other

- update Cargo.toml dependencies

## [0.0.12](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.11...moq-uring-v0.0.12) - 2026-10-05

### Other

- updated the following local packages: moq-net

## [0.0.11](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.10...moq-uring-v0.0.11) - 2026-10-03

### Other

- update Cargo.toml dependencies

## [0.0.10](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.9...moq-uring-v0.0.10) - 2026-09-30

### Fixed

- *(uring)* publish a local close only once its CONNECTION_CLOSE is staged ([#4431](https://github.com/moq-dev/moq/pull/4431))

### Other

- *(uring)* noq paces inside poll_transmit, not ignored ([#4400](https://github.com/moq-dev/moq/pull/4400))

## [0.0.9](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.8...moq-uring-v0.0.9) - 2026-09-27

### Other

- updated the following local packages: moq-net

## [0.0.8](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.7...moq-uring-v0.0.8) - 2026-09-26

### Other

- updated the following local packages: kio, moq-net

## [0.0.7](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.6...moq-uring-v0.0.7) - 2026-09-26

### Other

- updated the following local packages: moq-net

## [0.0.6](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.5...moq-uring-v0.0.6) - 2026-09-25

### Other

- updated the following local packages: moq-net

## [0.0.5](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.4...moq-uring-v0.0.5) - 2026-09-25

### Other

- updated the following local packages: moq-net

## [0.0.4](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.3...moq-uring-v0.0.4) - 2026-09-25

### Added

- *(moq-uring)* report a session's peer address and SNI to auth ([#4056](https://github.com/moq-dev/moq/pull/4056))

## [0.0.3](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.2...moq-uring-v0.0.3) - 2026-09-24

### Other

- updated the following local packages: moq-net

## [0.0.2](https://github.com/moq-dev/moq/compare/moq-uring-v0.0.1...moq-uring-v0.0.2) - 2026-09-23

### Fixed

- *(uring)* close cancelled handshakes ([#3932](https://github.com/moq-dev/moq/pull/3932))
- *(ci)* repair nightly builds hidden behind the first failure ([#3956](https://github.com/moq-dev/moq/pull/3956))

## [0.0.1](https://github.com/moq-dev/moq/releases/tag/moq-uring-v0.0.1) - 2026-09-23

### Added

- *(quic)* [**breaking**] build on moq-noq, the MoQ fork of noq ([#3866](https://github.com/moq-dev/moq/pull/3866))
- *(uring)* carry ECN on the io_uring UDP path ([#3821](https://github.com/moq-dev/moq/pull/3821))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] one name per announce, request, and origin config concept ([#3725](https://github.com/moq-dev/moq/pull/3725))
- *(net)* [**breaking**] fold serving into origin::Producer::dynamic and let broadcasts announce themselves ([#3400](https://github.com/moq-dev/moq/pull/3400))
- *(uring)* write qlog traces from the io_uring workers ([#3420](https://github.com/moq-dev/moq/pull/3420))
- *(uring)* report per-worker io_uring counters at /metrics ([#3408](https://github.com/moq-dev/moq/pull/3408))
- default QUIC backends to noq ([#3342](https://github.com/moq-dev/moq/pull/3342))
- *(net)* [**breaking**] announcements are prefix routes ([#3225](https://github.com/moq-dev/moq/pull/3225))
- *(uring)* serve QUIC from quinn-proto as well as quiche ([#3131](https://github.com/moq-dev/moq/pull/3131))
- *(relay)* serve QUIC from io_uring workers ([#3082](https://github.com/moq-dev/moq/pull/3082))
- *(uring)* speak WebTransport for browser peers ([#3081](https://github.com/moq-dev/moq/pull/3081))
- *(sock)* extract the shared listener plumbing and steer the uring endpoint ([#3078](https://github.com/moq-dev/moq/pull/3078))
- *(uring)* serve many QUIC connections per socket with an Endpoint ([#3073](https://github.com/moq-dev/moq/pull/3073))
- *(uring)* run moq-lite sessions over quiche on the worker ([#3033](https://github.com/moq-dev/moq/pull/3033))
- *(uring)* add the thread-per-core worker skeleton ([#3014](https://github.com/moq-dev/moq/pull/3014))
- *(uring)* add the M3 UDP batching spike ([#3003](https://github.com/moq-dev/moq/pull/3003))

### Fixed

- *(uring)* name the backend crate directly in the connection tests ([#3502](https://github.com/moq-dev/moq/pull/3502))
- *(uring)* bound teardown submit retries
- *(uring)* finish mandatory teardown submits
- *(uring)* submit residual teardown work
- *(uring)* bound teardown completion dispatch
- *(uring)* bound worker teardown
- *(uring)* cancel staged receives on worker drop
- *(uring)* close abandoned handshakes and stop conflating H3 codes ([#3110](https://github.com/moq-dev/moq/pull/3110))
- *(relay)* give the io_uring listener its certificate and mTLS ([#3116](https://github.com/moq-dev/moq/pull/3116))

### Other

- *(rs)* read constant-size chunks with as_chunks ([#3899](https://github.com/moq-dev/moq/pull/3899))
- *(uring)* [**breaking**] derive worker and steering identity from the socket ([#3865](https://github.com/moq-dev/moq/pull/3865))
- *(moq-sock)* [**breaking**] complete groups before serving ([#3832](https://github.com/moq-dev/moq/pull/3832))
- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- *(net)* [**breaking**] drive time and cache cleanup explicitly ([#3825](https://github.com/moq-dev/moq/pull/3825))
- *(quic)* [**breaking**] keep only the noq backend ([#3811](https://github.com/moq-dev/moq/pull/3811))
- *(moq-sock)* [**breaking**] centralize reuseport group formation ([#3414](https://github.com/moq-dev/moq/pull/3414))
- *(uring)* send owned stream buffers without copying ([#3293](https://github.com/moq-dev/moq/pull/3293))
- *(uring)* reuse egress driver allocations ([#3292](https://github.com/moq-dev/moq/pull/3292))
- *(net)* [**breaking**] name the hop identifier Hop, and fix three API shapes the review found ([#3252](https://github.com/moq-dev/moq/pull/3252))
- *(uring)* bound staged send guarantee
- *(uring)* clarify bounded worker teardown
- *(uring)* pin down what a send staged on the way out is owed ([#3153](https://github.com/moq-dev/moq/pull/3153))
- *(uring)* grow the UDP pools when a socket starves ([#3133](https://github.com/moq-dev/moq/pull/3133))
- *(uring)* use fast hashes for the quinn backend's trusted maps ([#3155](https://github.com/moq-dev/moq/pull/3155))
- *(uring)* use fast hashes for trusted packet maps ([#3135](https://github.com/moq-dev/moq/pull/3135))
- *(uring)* skip event sweeps between GSO trains ([#3134](https://github.com/moq-dev/moq/pull/3134))
- Compile the udp_tokio bench stub off Linux ([#3010](https://github.com/moq-dev/moq/pull/3010))
