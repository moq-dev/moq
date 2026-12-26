# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.12](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.11...moq-webrtc-v0.22.12) - 2026-12-26

### Added

- *(webrtc)* serve WHIP and WHEP as ICE-lite with bounded pending sessions ([#14215](https://github.com/moq-dev/moq/pull/14215))
- *(moq-uring)* one UDP port for QUIC, WebRTC, and SRT on io_uring ([#13565](https://github.com/moq-dev/moq/pull/13565))
- *(webrtc)* fall back to reachable catalog renditions in WHEP egress ([#13412](https://github.com/moq-dev/moq/pull/13412))
- *(hang,msf)* limit a catalog to 1 MiB and 256 renditions ([#13228](https://github.com/moq-dev/moq/pull/13228))
- *(hls,webrtc,cli)* resolve cross-broadcast catalog references in HLS and WHEP export ([#13298](https://github.com/moq-dev/moq/pull/13298))
- *(net,mux)* bound the live tracks one ingested publisher holds ([#12886](https://github.com/moq-dev/moq/pull/12886))
- *(webrtc)* tell an embedder when an accepted session connects ([#12882](https://github.com/moq-dev/moq/pull/12882))
- *(webrtc)* finish WHIP and WHEP imports before detach ([#12756](https://github.com/moq-dev/moq/pull/12756))
- *(webrtc)* serve WHIP and WHEP on a QUIC listener's shared port ([#12710](https://github.com/moq-dev/moq/pull/12710))

### Fixed

- *(webrtc)* learn at most 100 addresses of a peer in one session ([#13755](https://github.com/moq-dev/moq/pull/13755))
- *(webrtc)* move a media address only to a peer that proved it ([#13740](https://github.com/moq-dev/moq/pull/13740))
- *(webrtc)* take at most 100 ICE candidates in a description ([#13734](https://github.com/moq-dev/moq/pull/13734))
- *(webrtc)* let browsers play WHEP sound in time with the picture ([#13325](https://github.com/moq-dev/moq/pull/13325))
- *(webrtc,hls)* keep FFmpeg WHIP in sync, and test broadcast transcodes end to end ([#13123](https://github.com/moq-dev/moq/pull/13123))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- Consolidate moq-webrtc tests ([#14125](https://github.com/moq-dev/moq/pull/14125))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- *(rs)* drop the nested Clippy policies ([#12817](https://github.com/moq-dev/moq/pull/12817))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- *(webrtc)* measure WHIP ingest, WHEP fanout and session setup over seeded UDP ([#12772](https://github.com/moq-dev/moq/pull/12772))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

### Added

- `server::Config::max_sessions` limits the connected sessions, past which an offer fails with the new `Error::SessionLimit` (HTTP 503). It is unlimited by default.
- `server::Config::policy` restricts the peer addresses a server's sessions exchange datagrams with. It allows any by default.
- `server::Response::connected` returns a cloneable `server::Connected` handle whose `wait` returns `true` once the session's ICE connects, or `false` if it ended first.
- `Server::feed` serves WHIP and WHEP on a UDP port shared with other stacks, from a QUIC listener's `moq_tokio::quic::demux::WebRtc` (`moq_relay::Relay::webrtc`): replies leave from that port, its address is advertised for a candidate with port 0, and each session pins the remote its ICE selected to WebRTC until it ends or ICE moves. Once the feed ends, every session closes and new ones are refused.

### Changed

- The WHIP and WHEP server is an ICE-lite agent (`a=ice-lite`). It never contacts the addresses in an offer, and sends an address media only once the peer answered a check there. An ICE-lite offer is refused with `Error::InvalidSdp` (HTTP 400). A wildcard bind now advertises loopback and the host's routed addresses by default.
- At most 1,024 WHIP and WHEP sessions wait for ICE to connect. Past that, a new offer ends the oldest one from the IPv4 address or IPv6 /64 with the most.
- An offer over 256 media sections, counting ones the answer refuses, or 400 candidate lines is refused before it is parsed.
- WHEP and WHIP-push egress plays the best reachable catalog rendition: one whose referenced broadcast is refused, unannounced or offline, or whose track fails or ends, yields to the next at once, and a better one coming online takes the line at a keyframe.

## [0.22.11](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.10...moq-webrtc-v0.22.11) - 2026-12-26

### Fixed

- *(moq-hls)* limit catalogs, and what includes and playlists list

## [0.22.10](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.9...moq-webrtc-v0.22.10) - 2026-12-25

### Other

- updated the following local packages: moq-mux

## [0.22.9](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.8...moq-webrtc-v0.22.9) - 2026-12-24

### Other

- updated the following local packages: moq-net, moq-tokio, hang, moq-mux

## [0.22.8](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.7...moq-webrtc-v0.22.8) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net, hang, moq-mux, moq-crypto, kuic-sock, moq-tokio, kongest

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.6...moq-webrtc-v0.22.7) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.5...moq-webrtc-v0.22.6) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.4...moq-webrtc-v0.22.5) - 2026-12-20

### Added

- Negotiate DTLS 1.3, pace WHEP media and retransmissions per viewer, and report WHIP and WHEP wire bytes.

### Fixed

- Complete ICE answers for FFmpeg WHIP clients and finish ingests on clean peer close.
- Follow publisher replacements on a shared RTP timeline and reply from the address reached on wildcard sockets.

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.3...moq-webrtc-v0.22.4) - 2026-12-13

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.2...moq-webrtc-v0.22.3) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-mux, moq-tokio, hang

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.1...moq-webrtc-v0.22.2) - 2026-12-08

### Other

- updated the following local packages: moq-net, hang, moq-tokio, kio, moq-mux

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-webrtc-v0.22.0...moq-webrtc-v0.22.1) - 2026-12-07

### Other

- updated the following local packages: moq-mux

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.28...moq-webrtc-v0.22.0) - 2026-12-06

### Changed

- An ingest's tracks shift through one timebase onto the catalog's clock, its first frame landing at its arrival, so `sync.clock` times its frames, including on a clock fixed before the session.

## [0.3.12](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.11...moq-rtc-v0.3.12) - 2026-10-06

### Other

- updated the following local packages: moq-tokio

## [0.3.11](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.10...moq-rtc-v0.3.11) - 2026-10-05

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.3.10](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.9...moq-rtc-v0.3.10) - 2026-10-03

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.3.9](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.8...moq-rtc-v0.3.9) - 2026-09-30

### Fixed

- *(rtc)* redact WHIP and WHEP client URLs in logs ([#4457](https://github.com/moq-dev/moq/pull/4457))

## [0.3.8](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.7...moq-rtc-v0.3.8) - 2026-09-27

### Fixed

- *(egress)* single-rendition egress serves the best rendition ([#4293](https://github.com/moq-dev/moq/pull/4293))

## [0.3.7](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.6...moq-rtc-v0.3.7) - 2026-09-26

### Added

- end a broadcast with close() in every language ([#4031](https://github.com/moq-dev/moq/pull/4031))

## [0.3.6](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.5...moq-rtc-v0.3.6) - 2026-09-26

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.5](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.4...moq-rtc-v0.3.5) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.3.4](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.3...moq-rtc-v0.3.4) - 2026-09-25

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.3](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.2...moq-rtc-v0.3.3) - 2026-09-25

### Added

- *(gateway)* expose the loop and handler the gateway binaries run ([#3964](https://github.com/moq-dev/moq/pull/3964))

## [0.3.2](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.1...moq-rtc-v0.3.2) - 2026-09-24

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.1](https://github.com/moq-dev/moq/compare/moq-rtc-v0.3.0...moq-rtc-v0.3.1) - 2026-09-23

### Other

- updated the following local packages: moq-tokio, hang, moq-mux

## [0.3.0](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.11...moq-rtc-v0.3.0) - 2026-09-23

### Added

- *(gateway)* [**breaking**] align embedding APIs ([#3818](https://github.com/moq-dev/moq/pull/3818))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] announce prefixes on every wire; consumers read paths ([#3770](https://github.com/moq-dev/moq/pull/3770))

### Other

- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- *(net)* [**breaking**] drive time and cache cleanup explicitly ([#3825](https://github.com/moq-dev/moq/pull/3825))
- Merge origin/main into dev

## [0.2.11](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.10...moq-rtc-v0.2.11) - 2026-09-17

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.2.10](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.9...moq-rtc-v0.2.10) - 2026-09-13

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.2.9](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.8...moq-rtc-v0.2.9) - 2026-09-09

### Other

- *(deps)* bump the cargo group across 1 directory with 5 updates ([#3395](https://github.com/moq-dev/moq/pull/3395))

## [0.2.8](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.7...moq-rtc-v0.2.8) - 2026-09-02

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.2.7](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.6...moq-rtc-v0.2.7) - 2026-09-01

### Fixed

- *(rtc)* complete client media negotiation ([#3195](https://github.com/moq-dev/moq/pull/3195))

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.2.6](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.5...moq-rtc-v0.2.6) - 2026-08-26

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.2.5](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.4...moq-rtc-v0.2.5) - 2026-08-20

### Other

- *(deps)* bump the cargo group with 7 updates ([#2888](https://github.com/moq-dev/moq/pull/2888))

## [0.2.4](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.3...moq-rtc-v0.2.4) - 2026-08-14

### Fixed

- *(path)* resolve catalog references like URLs ([#2855](https://github.com/moq-dev/moq/pull/2855))
- *(rtc)* publish VP8 and VP9 dimensions ([#2845](https://github.com/moq-dev/moq/pull/2845))

## [0.2.3](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.2...moq-rtc-v0.2.3) - 2026-08-06

### Added

- *(hang)* declare a configurable 30s retention on media tracks, and fix relayed cache misses ([#2615](https://github.com/moq-dev/moq/pull/2615))

## [0.2.2](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.1...moq-rtc-v0.2.2) - 2026-07-25

### Added

- *(moq-mux)* caller-driven audio grouping via dumb importers ([#2496](https://github.com/moq-dev/moq/pull/2496))

### Fixed

- *(opus)* propagate pre-skip and encoder controls ([#2492](https://github.com/moq-dev/moq/pull/2492))

## [0.2.1](https://github.com/moq-dev/moq/compare/moq-rtc-v0.2.0...moq-rtc-v0.2.1) - 2026-07-24

### Other

- updated the following local packages: moq-mux

## [0.2.0](https://github.com/moq-dev/moq/compare/moq-rtc-v0.1.5...moq-rtc-v0.2.0) - 2026-07-22

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- [**breaking**] pre-bump API polish across the release batch ([#2423](https://github.com/moq-dev/moq/pull/2423))
- *(mux)* [**breaking**] unseal catalog renditions and make timelines explicit/shareable ([#2420](https://github.com/moq-dev/moq/pull/2420))
- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- Merge main into dev
- *(hang)* [**breaking**] non_exhaustive catalog sections, shared container::track_info, hang draft catch-up ([#2341](https://github.com/moq-dev/moq/pull/2341))
- Merge branch 'main' into dev
- Merge branch 'main' into dev

## [0.1.5](https://github.com/moq-dev/moq/compare/moq-rtc-v0.1.4...moq-rtc-v0.1.5) - 2026-07-17

### Fixed

- *(moq-rtc)* handle IPv4-mapped peers on a dual-stack socket ([#2327](https://github.com/moq-dev/moq/pull/2327))

## [0.1.4](https://github.com/moq-dev/moq/compare/moq-rtc-v0.1.3...moq-rtc-v0.1.4) - 2026-07-15

### Fixed

- *(moq-rtc)* synchronize RTP clocks with sender reports ([#2267](https://github.com/moq-dev/moq/pull/2267))

## [0.1.3](https://github.com/moq-dev/moq/compare/moq-rtc-v0.1.2...moq-rtc-v0.1.3) - 2026-07-12

### Other

- Add RTC H.265 and AV1 ingest bridges ([#2139](https://github.com/moq-dev/moq/pull/2139))

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-rtc-v0.1.1...moq-rtc-v0.1.2) - 2026-07-09

### Other

- Per-track timeline index for each media track ([#2109](https://github.com/moq-dev/moq/pull/2109))

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-rtc-v0.1.0...moq-rtc-v0.1.1) - 2026-07-05

### Other

- *(deps)* bump the cargo group with 9 updates ([#2098](https://github.com/moq-dev/moq/pull/2098))

## [0.0.1](https://github.com/moq-dev/moq/releases/tag/moq-rtc-v0.0.1) - 2026-06-30

### Added

- *(moq-rtc)* add WebRTC (WHIP/WHEP) gateway ([#1916](https://github.com/moq-dev/moq/pull/1916))

### Other

- abort sessions that never receive ICE candidates ([#1951](https://github.com/moq-dev/moq/pull/1951))
- *(deps)* bump the cargo group across 1 directory with 18 updates ([#1942](https://github.com/moq-dev/moq/pull/1942))
- [codex] expose moq-rtc session runner ([#1931](https://github.com/moq-dev/moq/pull/1931))
- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))
