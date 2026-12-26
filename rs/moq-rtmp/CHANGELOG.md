# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.12](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.11...moq-rtmp-v0.22.12) - 2026-12-26

### Added

- *(rtmp)* add a per-track HeaderCache and Message keyframe helpers ([#13954](https://github.com/moq-dev/moq/pull/13954))
- *(net,mux)* bound the live tracks one ingested publisher holds ([#12886](https://github.com/moq-dev/moq/pull/12886))
- *(mux)* declare static jitter, framerate, and bitrate in the first catalog ([#12862](https://github.com/moq-dev/moq/pull/12862))
- *(rtmp)* watch a pending publish and keep a forward's remote when the import fails ([#12893](https://github.com/moq-dev/moq/pull/12893))

### Fixed

- *(rtmp)* evict the heaviest source from a full pending table ([#14184](https://github.com/moq-dev/moq/pull/14184))
- *(mux)* number enhanced-RTMP video multitrack as packet type 6 ([#14174](https://github.com/moq-dev/moq/pull/14174))
- *(mux)* parse a config record once and hold it to the parameter set limit ([#13746](https://github.com/moq-dev/moq/pull/13746))
- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))

### Other

- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(rtmp)* consolidate the moq-rtmp server and dial tests ([#14124](https://github.com/moq-dev/moq/pull/14124))
- Adopt kodecs-rtmp's role-based server and client API ([#13421](https://github.com/moq-dev/moq/pull/13421))
- Benchmark moq-rtmp, moq-srt (on simulated UDP), and moq-rtsp TCP ingest on swole ([#12711](https://github.com/moq-dev/moq/pull/12711))
- Cooperatively stop moq import on Ctrl-C/SIGTERM and finish active tracks ([#12496](https://github.com/moq-dev/moq/pull/12496))

## [0.22.11](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.10...moq-rtmp-v0.22.11) - 2026-12-26

### Other

- updated the following local packages: hang, moq-mux

## [0.22.10](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.9...moq-rtmp-v0.22.10) - 2026-12-25

### Fixed

- *(mux)* parse a config record once and hold it to the parameter set limit

## [0.22.9](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.8...moq-rtmp-v0.22.9) - 2026-12-24

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.22.8](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.7...moq-rtmp-v0.22.8) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net, hang, moq-mux, kuic-sock

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.6...moq-rtmp-v0.22.7) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.5...moq-rtmp-v0.22.6) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.4...moq-rtmp-v0.22.5) - 2026-12-20

### Added

- Applications can forward a publication or drive raw publish and import operations.

### Fixed

- Stop pulling on `PlaybackFinished` and keep stream keys out of ignored-event logs.

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.3...moq-rtmp-v0.22.4) - 2026-12-13

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.2...moq-rtmp-v0.22.3) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.1...moq-rtmp-v0.22.2) - 2026-12-08

### Other

- updated the following local packages: moq-net, hang, kio, moq-mux

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.22.0...moq-rtmp-v0.22.1) - 2026-12-07

### Other

- updated the following local packages: moq-mux

## [0.3.25](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.24...moq-rtmp-v0.3.25) - 2026-11-23

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.24](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.23...moq-rtmp-v0.3.24) - 2026-11-11

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.23](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.22...moq-rtmp-v0.3.23) - 2026-11-08

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.22](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.21...moq-rtmp-v0.3.22) - 2026-11-05

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.21](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.20...moq-rtmp-v0.3.21) - 2026-11-03

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.20](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.19...moq-rtmp-v0.3.20) - 2026-11-03

### Other

- backport main's benchmark cases to release for the pre-cut pairing

## [0.3.19](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.18...moq-rtmp-v0.3.19) - 2026-10-30

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.3.18](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.17...moq-rtmp-v0.3.18) - 2026-10-28

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.17](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.16...moq-rtmp-v0.3.17) - 2026-10-22

### Other

- backport main's benchmarks to release for before/after runs

## [0.3.16](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.15...moq-rtmp-v0.3.16) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.15](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.14...moq-rtmp-v0.3.15) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.14](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.13...moq-rtmp-v0.3.14) - 2026-10-14

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.13](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.12...moq-rtmp-v0.3.13) - 2026-10-13

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.12](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.11...moq-rtmp-v0.3.12) - 2026-10-11

### Fixed

- *(rtmp)* reassemble interleaved chunk streams independently ([#4735](https://github.com/moq-dev/moq/pull/4735))

## [0.3.11](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.10...moq-rtmp-v0.3.11) - 2026-10-05

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.10](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.9...moq-rtmp-v0.3.10) - 2026-10-03

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.9](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.8...moq-rtmp-v0.3.9) - 2026-09-30

### Added

- *(rtmp)* let an RTMP listener refuse plaintext ([#4452](https://github.com/moq-dev/moq/pull/4452))

### Fixed

- *(rtmp)* bound AMF0 nesting ([#4471](https://github.com/moq-dev/moq/pull/4471))

## [0.3.8](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.7...moq-rtmp-v0.3.8) - 2026-09-27

### Fixed

- *(egress)* single-rendition egress serves the best rendition ([#4293](https://github.com/moq-dev/moq/pull/4293))

## [0.3.7](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.6...moq-rtmp-v0.3.7) - 2026-09-26

### Added

- end a broadcast with close() in every language ([#4031](https://github.com/moq-dev/moq/pull/4031))

## [0.3.6](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.5...moq-rtmp-v0.3.6) - 2026-09-26

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.5](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.4...moq-rtmp-v0.3.5) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.3.4](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.3...moq-rtmp-v0.3.4) - 2026-09-25

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.3](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.2...moq-rtmp-v0.3.3) - 2026-09-25

### Added

- *(gateway)* expose the loop and handler the gateway binaries run ([#3964](https://github.com/moq-dev/moq/pull/3964))

## [0.3.2](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.1...moq-rtmp-v0.3.2) - 2026-09-24

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.3.1](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.3.0...moq-rtmp-v0.3.1) - 2026-09-23

### Other

- updated the following local packages: moq-tokio, hang, moq-mux

## [0.3.0](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.11...moq-rtmp-v0.3.0) - 2026-09-23

### Added

- *(gateway)* [**breaking**] align embedding APIs ([#3818](https://github.com/moq-dev/moq/pull/3818))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(rtmp)* report the connect tcUrl on a publish or play request

### Other

- Merge origin/main into dev

## [0.2.11](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.10...moq-rtmp-v0.2.11) - 2026-09-17

### Other

- updated the following local packages: moq-net, moq-mux, moq-native, hang

## [0.2.10](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.9...moq-rtmp-v0.2.10) - 2026-09-13

### Other

- updated the following local packages: moq-net, moq-native, hang, moq-mux

## [0.2.9](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.8...moq-rtmp-v0.2.9) - 2026-09-09

### Fixed

- *(moq-native)* stop logging credentials in relay URLs and RTMP stream keys ([#3379](https://github.com/moq-dev/moq/pull/3379))

## [0.2.8](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.7...moq-rtmp-v0.2.8) - 2026-09-02

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-native

## [0.2.7](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.6...moq-rtmp-v0.2.7) - 2026-09-01

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.2.6](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.5...moq-rtmp-v0.2.6) - 2026-08-26

### Fixed

- *(native)* apply TLS hostname to WebSocket fallback ([#3083](https://github.com/moq-dev/moq/pull/3083))

## [0.2.5](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.4...moq-rtmp-v0.2.5) - 2026-08-20

### Other

- updated the following local packages: moq-mux

## [0.2.4](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.3...moq-rtmp-v0.2.4) - 2026-08-06

### Added

- fail-fast retries: jittered backoff bounded by time, not error type ([#2647](https://github.com/moq-dev/moq/pull/2647))

## [0.2.3](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.2...moq-rtmp-v0.2.3) - 2026-08-05

### Fixed

- *(rtmp,native)* close two keep-alive gaps on the accept side ([#2644](https://github.com/moq-dev/moq/pull/2644))

## [0.2.2](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.1...moq-rtmp-v0.2.2) - 2026-07-25

### Other

- updated the following local packages: moq-mux

## [0.2.1](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.2.0...moq-rtmp-v0.2.1) - 2026-07-24

### Other

- updated the following local packages: moq-mux

## [0.2.0](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.1.3...moq-rtmp-v0.2.0) - 2026-07-22

### Added

- *(net)* unannounce as soon as the last route detaches ([#2419](https://github.com/moq-dev/moq/pull/2419))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- [**breaking**] pre-bump API polish across the release batch ([#2423](https://github.com/moq-dev/moq/pull/2423))
- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- Merge origin/main into dev

## [0.1.3](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.1.2...moq-rtmp-v0.1.3) - 2026-07-12

### Other

- reject unsupported RTMP FourCC plays ([#2135](https://github.com/moq-dev/moq/pull/2135))

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.1.1...moq-rtmp-v0.1.2) - 2026-07-09

### Added

- *(moq-rtmp,moq-srt)* less aggressive default egress latency ([#2118](https://github.com/moq-dev/moq/pull/2118))

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.1.0...moq-rtmp-v0.1.1) - 2026-07-05

### Other

- *(deps)* bump the cargo group with 9 updates ([#2098](https://github.com/moq-dev/moq/pull/2098))

## [0.1.0](https://github.com/moq-dev/moq/compare/moq-rtmp-v0.0.1...moq-rtmp-v0.1.0) - 2026-07-04

### Added

- *(moq-rtmp,moq-mux)* enhanced-RTMP capsEx negotiation + multitrack ([#2068](https://github.com/moq-dev/moq/pull/2068))
- *(moq-cli)* per-sink frame-drop latency for the export gateways ([#1998](https://github.com/moq-dev/moq/pull/1998))
- *(moq-mux)* add MP3 audio support for FLV/RTMP ([#1967](https://github.com/moq-dev/moq/pull/1967))

### Other

- *(release)* bump moq-rtmp/srt/rtc/hls to 0.1.0 ([#2035](https://github.com/moq-dev/moq/pull/2035))
- Enable TCP keepalive on the HTTP/WebSocket listener and RTMP client ([#2069](https://github.com/moq-dev/moq/pull/2069))
- Advertise enhanced-RTMP capabilities on connect (vendor rml_rtmp as a private module) ([#2060](https://github.com/moq-dev/moq/pull/2060))
- [codex] Fix RTMP play resolve timeout ([#2018](https://github.com/moq-dev/moq/pull/2018))
- [codex] share RTMP active publish paths ([#2019](https://github.com/moq-dev/moq/pull/2019))
- unified endpoint grammar (binary renamed to `moq`) ([#1985](https://github.com/moq-dev/moq/pull/1985))
- add client (dial-out) role ([#1982](https://github.com/moq-dev/moq/pull/1982))
- convert to library-only crates ([#1975](https://github.com/moq-dev/moq/pull/1975))

## [0.0.1](https://github.com/moq-dev/moq/releases/tag/moq-rtmp-v0.0.1) - 2026-06-30

### Added

- *(moq-rtmp)* RTMP/E-RTMP gateway + enhanced-RTMP FLV codecs on main ([#1914](https://github.com/moq-dev/moq/pull/1914))

### Other

- *(deps)* bump the cargo group across 1 directory with 18 updates ([#1942](https://github.com/moq-dev/moq/pull/1942))
- [codex] Route HLS CLI import through moq-hls ([#1939](https://github.com/moq-dev/moq/pull/1939))
- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))
