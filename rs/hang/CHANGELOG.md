# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.8](https://github.com/moq-dev/moq/compare/hang-v0.22.7...hang-v0.22.8) - 2026-12-26

### Added

- *(mux,hang,cli)* replay catalog history in unbounded fMP4, MP4, H.264, and H.265 exports ([#14019](https://github.com/moq-dev/moq/pull/14019))
- *(hang,srt)* carry SRT ingest link stats in broadcast reports ([#13958](https://github.com/moq-dev/moq/pull/13958))
- *(hang,msf)* limit a catalog to 1 MiB and 256 renditions ([#13228](https://github.com/moq-dev/moq/pull/13228))
- *(hang,watch)* thumbnail previews, time-ranged stills, and hover playback ([#12884](https://github.com/moq-dev/moq/pull/12884))
- *(hang)* report publisher transport bitrate and sampling span ([#12698](https://github.com/moq-dev/moq/pull/12698))

### Fixed

- *(moq-hls)* limit what includes and playlists list ([#14259](https://github.com/moq-dev/moq/pull/14259))
- *(net)* deliver every group a reader already holds, however late ([#13741](https://github.com/moq-dev/moq/pull/13741))
- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))
- *(hang)* drop a retired archive section instead of refusing the catalog ([#13281](https://github.com/moq-dev/moq/pull/13281))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(rs)* consolidate the json, auth, watch, crypto, qmux and media library suites ([#13946](https://github.com/moq-dev/moq/pull/13946))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- Revert unreleased echo bitrate adaptation and deprecate 0.22 .echo APIs ([#13222](https://github.com/moq-dev/moq/pull/13222))
- correct raw track, announce, and route guidance in the SDK guides ([#13040](https://github.com/moq-dev/moq/pull/13040))
- Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish ([#12313](https://github.com/moq-dev/moq/pull/12313))

### Added

- `Error::TooLarge`, `Error::TooManyRenditions`, and `Error::TooManyIncludes`: reading or writing a catalog refuses one over 1 MiB of JSON, 256 video, audio, text, and thumbnail renditions, or 256 includes, and `catalog::Consumer` reads one snapshot per group.

## [0.22.7](https://github.com/moq-dev/moq/compare/hang-v0.22.6...hang-v0.22.7) - 2026-12-26

### Fixed

- *(moq-hls)* limit catalogs, and what includes and playlists list

## [0.22.6](https://github.com/moq-dev/moq/compare/hang-v0.22.5...hang-v0.22.6) - 2026-12-24

### Other

- updated the following local packages: moq-net, moq-json

## [0.22.5](https://github.com/moq-dev/moq/compare/hang-v0.22.4...hang-v0.22.5) - 2026-12-24

### Fixed

- *(hang)* drop retired root archive section in Catalog<Extra> (backport #13281)

## [0.22.4](https://github.com/moq-dev/moq/compare/hang-v0.22.3...hang-v0.22.4) - 2026-12-20

### Added

- Catalogs can describe audio rendition languages, CEA-608 captions and thumbnail previews.

### Fixed

- Reject invalid VP9 range flags and PCM metadata.

## [0.22.3](https://github.com/moq-dev/moq/compare/hang-v0.22.2...hang-v0.22.3) - 2026-12-13

### Other

- updated the following local packages: moq-net, moq-json

## [0.22.2](https://github.com/moq-dev/moq/compare/hang-v0.22.1...hang-v0.22.2) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-json

## [0.22.1](https://github.com/moq-dev/moq/compare/hang-v0.22.0...hang-v0.22.1) - 2026-12-08

### Other

- correct two shipped 0.22.0 entries against the released API
- head the shipped 0.22.0 changelog entries under their versions

## [0.22.0](https://github.com/moq-dev/moq/compare/hang-v0.21.25...hang-v0.22.0) - 2026-12-06

### Changed

- [**breaking**] The catalog's `sync` section (`sync.clock`, `sync.interval`) replaces the root `archive` and `clock`, which are ignored. HLS and DASH export number segments on `sync.interval`, so a broadcast without it is not HLS-renderable. See `MIGRATE.md`.

## [0.21.25](https://github.com/moq-dev/moq/compare/hang-v0.21.24...hang-v0.21.25) - 2026-11-23

### Fixed

- *(hang)* refuse malformed H.264 codec fields (backport #6847)

## [0.21.24](https://github.com/moq-dev/moq/compare/hang-v0.21.23...hang-v0.21.24) - 2026-11-11

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.23](https://github.com/moq-dev/moq/compare/hang-v0.21.22...hang-v0.21.23) - 2026-11-08

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.22](https://github.com/moq-dev/moq/compare/hang-v0.21.21...hang-v0.21.22) - 2026-11-05

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.21](https://github.com/moq-dev/moq/compare/hang-v0.21.20...hang-v0.21.21) - 2026-11-03

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.20](https://github.com/moq-dev/moq/compare/hang-v0.21.19...hang-v0.21.20) - 2026-11-03

### Other

- updated the following local packages: kio, moq-net, moq-json

## [0.21.19](https://github.com/moq-dev/moq/compare/hang-v0.21.18...hang-v0.21.19) - 2026-10-30

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.18](https://github.com/moq-dev/moq/compare/hang-v0.21.17...hang-v0.21.18) - 2026-10-28

### Fixed

- *(moq-mux)* send the H.265 picture aspect, not the pixel aspect (backport #5574)

## [0.21.17](https://github.com/moq-dev/moq/compare/hang-v0.21.16...hang-v0.21.17) - 2026-10-22

### Other

- updated the following local packages: kio, moq-net, moq-json

## [0.21.16](https://github.com/moq-dev/moq/compare/hang-v0.21.15...hang-v0.21.16) - 2026-10-16

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.15](https://github.com/moq-dev/moq/compare/hang-v0.21.14...hang-v0.21.15) - 2026-10-16

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.14](https://github.com/moq-dev/moq/compare/hang-v0.21.13...hang-v0.21.14) - 2026-10-14

### Fixed

- *(hang)* ignore incompatible archive metadata in catalogs (backport #5485) ([#5520](https://github.com/moq-dev/moq/pull/5520))

## [0.21.13](https://github.com/moq-dev/moq/compare/hang-v0.21.12...hang-v0.21.13) - 2026-10-13

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.12](https://github.com/moq-dev/moq/compare/hang-v0.21.11...hang-v0.21.12) - 2026-10-11

### Fixed

- *(hang)* accept AV1 profile 2 codec strings ([#5064](https://github.com/moq-dev/moq/pull/5064))

## [0.21.11](https://github.com/moq-dev/moq/compare/hang-v0.21.10...hang-v0.21.11) - 2026-10-05

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.10](https://github.com/moq-dev/moq/compare/hang-v0.21.9...hang-v0.21.10) - 2026-10-03

### Fixed

- *(auth,hang)* out-of-range auth durations and catalog walls no longer panic ([#4600](https://github.com/moq-dev/moq/pull/4600))

## [0.21.9](https://github.com/moq-dev/moq/compare/hang-v0.21.8...hang-v0.21.9) - 2026-09-30

### Other

- updated the following local packages: kio, moq-net, moq-json

## [0.21.8](https://github.com/moq-dev/moq/compare/hang-v0.21.7...hang-v0.21.8) - 2026-09-27

### Added

- *(mux)* detect delay and jitter on JSON and binary tracks ([#4270](https://github.com/moq-dev/moq/pull/4270))

### Fixed

- *(egress)* single-rendition egress serves the best rendition ([#4293](https://github.com/moq-dev/moq/pull/4293))

## [0.21.7](https://github.com/moq-dev/moq/compare/hang-v0.21.6...hang-v0.21.7) - 2026-09-26

### Added

- *(moq-mux)* catalog delay measures cross-rendition encoder lateness ([#4170](https://github.com/moq-dev/moq/pull/4170))

## [0.21.6](https://github.com/moq-dev/moq/compare/hang-v0.21.5...hang-v0.21.6) - 2026-09-26

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.5](https://github.com/moq-dev/moq/compare/hang-v0.21.4...hang-v0.21.5) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.4](https://github.com/moq-dev/moq/compare/hang-v0.21.3...hang-v0.21.4) - 2026-09-25

### Added

- *(mux)* measure encoder flush jitter per rendition ([#3940](https://github.com/moq-dev/moq/pull/3940))

## [0.21.3](https://github.com/moq-dev/moq/compare/hang-v0.21.2...hang-v0.21.3) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.2](https://github.com/moq-dev/moq/compare/hang-v0.21.1...hang-v0.21.2) - 2026-09-24

### Other

- updated the following local packages: moq-net, moq-json

## [0.21.1](https://github.com/moq-dev/moq/compare/hang-v0.21.0...hang-v0.21.1) - 2026-09-23

### Other

- updated the following local packages: moq-tokio

## [0.21.0](https://github.com/moq-dev/moq/compare/hang-v0.20.13...hang-v0.21.0) - 2026-09-23

### Added

- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] announce prefixes on every wire; consumers read paths ([#3770](https://github.com/moq-dev/moq/pull/3770))
- *(hang)* [**breaking**] one continuous broadcast clock at the catalog root ([#3675](https://github.com/moq-dev/moq/pull/3675))

### Fixed

- *(hang)* refuse a malformed text catalog section in JS too

### Other

- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(quic)* [**breaking**] keep only the noq backend ([#3811](https://github.com/moq-dev/moq/pull/3811))
- Merge origin/main into dev
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914

### Changed

- [**breaking**] Replace the catalog root `timeline` entry with `archive`. The
  flattened timeline fields stay;
  optional `replay`, `store`, and `version` advertise a durable recording.
- [**breaking**] Replace the archive timeline `wall` field with a root `clock`
  section (`{wall, timescale}`). Wall time is one fixed broadcast mapping: PTS zero in the
  clock timescale since the moq epoch, with every track and the archive index converting
  into it. Zero timescales, explicit null timescales, and wall values past the JSON-safe integer
  range are refused.

### Added

- Human-readable labels for audio and video renditions.
- Shared `catalog::stalled::Detector` for publishers to set the per-rendition `stalled` catalog flag.

## [0.20.13](https://github.com/moq-dev/moq/compare/hang-v0.20.12...hang-v0.20.13) - 2026-09-17

### Other

- updated the following local packages: moq-net

## [0.20.12](https://github.com/moq-dev/moq/compare/hang-v0.20.11...hang-v0.20.12) - 2026-09-13

### Other

- updated the following local packages: moq-net

## [0.20.11](https://github.com/moq-dev/moq/compare/hang-v0.20.10...hang-v0.20.11) - 2026-09-09

### Other

- updated the following local packages: moq-net

## [0.20.10](https://github.com/moq-dev/moq/compare/hang-v0.20.9...hang-v0.20.10) - 2026-09-02

### Other

- updated the following local packages: moq-net

## [0.20.9](https://github.com/moq-dev/moq/compare/hang-v0.20.8...hang-v0.20.9) - 2026-09-01

### Other

- updated the following local packages: moq-net

## [0.20.8](https://github.com/moq-dev/moq/compare/hang-v0.20.7...hang-v0.20.8) - 2026-09-01

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.20.7](https://github.com/moq-dev/moq/compare/hang-v0.20.6...hang-v0.20.7) - 2026-08-26

### Other

- updated the following local packages: moq-net

## [0.20.6](https://github.com/moq-dev/moq/compare/hang-v0.20.5...hang-v0.20.6) - 2026-08-20

### Added

- *(hang)* signal stalled video renditions ([#2865](https://github.com/moq-dev/moq/pull/2865))

## [0.20.5](https://github.com/moq-dev/moq/compare/hang-v0.20.4...hang-v0.20.5) - 2026-08-14

### Fixed

- *(path)* resolve catalog references like URLs ([#2855](https://github.com/moq-dev/moq/pull/2855))

## [0.20.4](https://github.com/moq-dev/moq/compare/hang-v0.20.3...hang-v0.20.4) - 2026-08-06

### Added

- *(hang)* declare a configurable 30s retention on media tracks, and fix relayed cache misses ([#2615](https://github.com/moq-dev/moq/pull/2615))

## [0.20.3](https://github.com/moq-dev/moq/compare/hang-v0.20.2...hang-v0.20.3) - 2026-08-05

### Fixed

- *(hang)* reverse bits, not bytes, in the HEVC codec string ([#2658](https://github.com/moq-dev/moq/pull/2658))

### Other

- *(rs)* clean up pedantic clippy warnings ([#2621](https://github.com/moq-dev/moq/pull/2621))

## [0.20.2](https://github.com/moq-dev/moq/compare/hang-v0.20.1...hang-v0.20.2) - 2026-07-27

### Fixed

- *(hang)* reject a non-hex catalog description instead of misreading it ([#2516](https://github.com/moq-dev/moq/pull/2516))

## [0.20.1](https://github.com/moq-dev/moq/compare/hang-v0.20.0...hang-v0.20.1) - 2026-07-25

### Added

- *(bindings)* expose shared video properties ([#2457](https://github.com/moq-dev/moq/pull/2457))
- *(moq-audio)* add PCM codec ([#2493](https://github.com/moq-dev/moq/pull/2493))

### Fixed

- *(hang)* preserve audio codec kind discriminants ([#2511](https://github.com/moq-dev/moq/pull/2511))

## [0.20.0](https://github.com/moq-dev/moq/compare/hang-v0.19.5...hang-v0.20.0) - 2026-07-22

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- [**breaking**] pre-bump API polish across the release batch ([#2423](https://github.com/moq-dev/moq/pull/2423))
- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- *(hang)* [**breaking**] non_exhaustive catalog sections, shared container::track_info, hang draft catch-up ([#2341](https://github.com/moq-dev/moq/pull/2341))
- align media docs and priorities ([#2336](https://github.com/moq-dev/moq/pull/2336))
- *(moq-net)* [**breaking**] remove Announced::Restart; a replacement is an unannounce/announce pair ([#2307](https://github.com/moq-dev/moq/pull/2307))
- *(net)* remove implicit frame timestamp helpers ([#2232](https://github.com/moq-dev/moq/pull/2232))
- moq-net + js/net: pre-merge API hardening for moq-lite-05 ([#2170](https://github.com/moq-dev/moq/pull/2170))
- Merge origin/main into dev

## [0.19.5](https://github.com/moq-dev/moq/compare/hang-v0.19.4...hang-v0.19.5) - 2026-07-09

### Other

- Per-track timeline index for each media track ([#2109](https://github.com/moq-dev/moq/pull/2109))

## [0.19.4](https://github.com/moq-dev/moq/compare/hang-v0.19.3...hang-v0.19.4) - 2026-07-04

### Added

- *(moq-mux)* add FLAC support (catalog + mp4/mkv import/export) ([#1969](https://github.com/moq-dev/moq/pull/1969))
- *(moq-mux)* add MP3 audio support for FLV/RTMP ([#1967](https://github.com/moq-dev/moq/pull/1967))

### Other

- Avoid moq-net and hang release breakage ([#2077](https://github.com/moq-dev/moq/pull/2077))
- [codex] Future-proof moq-net metadata structs ([#2046](https://github.com/moq-dev/moq/pull/2046))

## [0.19.3](https://github.com/moq-dev/moq/compare/hang-v0.19.2...hang-v0.19.3) - 2026-06-30

### Added

- *(hang)* compressed catalog track (catalog.json.z) ([#1904](https://github.com/moq-dev/moq/pull/1904))

### Other

- [codex] Route HLS CLI import through moq-hls ([#1939](https://github.com/moq-dev/moq/pull/1939))
- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))

## [0.19.2](https://github.com/moq-dev/moq/compare/hang-v0.19.1...hang-v0.19.2) - 2026-06-19

### Fixed

- *(hang)* omit empty HEVC constraint component in codec string ([#1781](https://github.com/moq-dev/moq/pull/1781))

## [0.19.1](https://github.com/moq-dev/moq/compare/hang-v0.19.0...hang-v0.19.1) - 2026-06-16

### Other

- ingest and export legacy non-browser broadcast audio over MPEG-TS mp2, ac-3 & e-ac-3 ([#1701](https://github.com/moq-dev/moq/pull/1701))
- *(demo,doc)* drop redundant /anon prefix from localhost URLs ([#1688](https://github.com/moq-dev/moq/pull/1688))

## [0.19.0](https://github.com/moq-dev/moq/compare/hang-v0.18.1...hang-v0.19.0) - 2026-06-10

### Added

- *(hang,json,moq-mux)* generic catalog with application extensions ([#1658](https://github.com/moq-dev/moq/pull/1658))

### Fixed

- *(moq-relay)* classify malformed auth-API JSON as an upstream 502

### Other

- Revert accidental commit 24d25604 (moq-native connect/reconnect refactor)
- *(moq-native)* migrate from anyhow to thiserror ([#1651](https://github.com/moq-dev/moq/pull/1651))

## [0.18.1](https://github.com/moq-dev/moq/compare/hang-v0.18.0...hang-v0.18.1) - 2026-05-30

### Other

- route Android logs to logcat ([#1541](https://github.com/moq-dev/moq/pull/1541))

## [0.18.0](https://github.com/moq-dev/moq/compare/hang-v0.17.0...hang-v0.18.0) - 2026-05-24

### Other

- non_exhaustive VideoConfig/AudioConfig with constructors ([#1485](https://github.com/moq-dev/moq/pull/1485))

## [0.17.0](https://github.com/moq-dev/moq/compare/hang-v0.16.1...hang-v0.17.0) - 2026-05-23

### Other

- Add Low Overhead Container (LOC) frame format support ([#1388](https://github.com/moq-dev/moq/pull/1388))
- re-emit deprecated CMAF timescale/trackId in catalog ([#1440](https://github.com/moq-dev/moq/pull/1440))

## [0.16.1](https://github.com/moq-dev/moq/compare/hang-v0.16.0...hang-v0.16.1) - 2026-05-20

### Other

- rename moq-lite package to moq-net ([#1428](https://github.com/moq-dev/moq/pull/1428))

## [0.16.0](https://github.com/moq-dev/moq/compare/hang-v0.15.8...hang-v0.16.0) - 2026-05-07

### Other

- moq-mux backport + dual-API cleanup ([#1341](https://github.com/moq-dev/moq/pull/1341))
- Revert moq-lite FETCH/Subscription API changes ([#1372](https://github.com/moq-dev/moq/pull/1372))
- add fetch_group API + TrackDynamic ([#1357](https://github.com/moq-dev/moq/pull/1357))
- backport Subscription model API for FETCH readiness ([#1348](https://github.com/moq-dev/moq/pull/1348))
- hop-based clustering ([#1322](https://github.com/moq-dev/moq/pull/1322))

## [0.15.8](https://github.com/moq-dev/moq/compare/hang-v0.15.7...hang-v0.15.8) - 2026-04-19

### Other

- Add README files for Rust crates ([#1284](https://github.com/moq-dev/moq/pull/1284))
- Clarify group delivery semantics with recv_group and next_group_ordered ([#1324](https://github.com/moq-dev/moq/pull/1324))

## [0.15.7](https://github.com/moq-dev/moq/compare/hang-v0.15.6...hang-v0.15.7) - 2026-04-09

### Other

- Add automatic reconnection with exponential backoff ([#1246](https://github.com/moq-dev/moq/pull/1246))

## [0.15.6](https://github.com/moq-dev/moq/compare/hang-v0.15.5...hang-v0.15.6) - 2026-04-03

### Other

- Auto-pause emulation when no viewers are watching ([#1201](https://github.com/moq-dev/moq/pull/1201))

## [0.15.5](https://github.com/moq-dev/moq/compare/hang-v0.15.4...hang-v0.15.5) - 2026-04-03

### Other

- Add Markdown linting with remark configuration ([#1183](https://github.com/moq-dev/moq/pull/1183))
- Add moq-relay release workflow and Nix cache configuration ([#1178](https://github.com/moq-dev/moq/pull/1178))

## [0.15.4](https://github.com/moq-dev/moq/compare/hang-v0.15.3...hang-v0.15.4) - 2026-03-25

### Other

- Add generic ordered::Consumer/Producer to moq-mux ([#1155](https://github.com/moq-dev/moq/pull/1155))

## [0.15.3](https://github.com/moq-dev/moq/compare/hang-v0.15.2...hang-v0.15.3) - 2026-03-18

### Other

- Remove unused dev-dependencies and bump @moq/qmux ([#1126](https://github.com/moq-dev/moq/pull/1126))

## [0.15.2](https://github.com/moq-dev/moq/compare/hang-v0.15.1...hang-v0.15.2) - 2026-03-13

### Other

- Set MSRV to 1.85 (edition 2024) ([#1083](https://github.com/moq-dev/moq/pull/1083))
- Fix OrderedConsumer... for good? ([#1054](https://github.com/moq-dev/moq/pull/1054))

## [0.15.0](https://github.com/moq-dev/moq/compare/hang-v0.14.0...hang-v0.15.0) - 2026-03-03

### Other

- OrderedProducer API with max_group_duration ([#1007](https://github.com/moq-dev/moq/pull/1007))
- Tweak the API to revert some breaking changes. ([#1036](https://github.com/moq-dev/moq/pull/1036))
- Add some tests for the ordered consumer. ([#1029](https://github.com/moq-dev/moq/pull/1029))
- Fix an infinite loop in OrderedConsumer ([#1027](https://github.com/moq-dev/moq/pull/1027))
- Add moq-msf crate for MSF catalog support ([#993](https://github.com/moq-dev/moq/pull/993))
- Make Encode trait fallible ([#1000](https://github.com/moq-dev/moq/pull/1000))
- Replace tokio::sync::watch with custom Producer/Subscriber ([#996](https://github.com/moq-dev/moq/pull/996))

## [0.14.0](https://github.com/moq-dev/moq/compare/hang-v0.13.1...hang-v0.14.0) - 2026-02-12

### Other

- Error cleanup ([#944](https://github.com/moq-dev/moq/pull/944))
- Reduce the moq-lite API size ([#943](https://github.com/moq-dev/moq/pull/943))

## [0.13.1](https://github.com/moq-dev/moq/compare/hang-v0.13.0...hang-v0.13.1) - 2026-02-09

### Other

- Fix video track naming to handle empty extensions ([#934](https://github.com/moq-dev/moq/pull/934))
- native client integration guide ([#931](https://github.com/moq-dev/moq/pull/931))
- Run unit tests in CI ([#921](https://github.com/moq-dev/moq/pull/921))

## [0.12.0](https://github.com/moq-dev/moq/compare/hang-v0.11.0...hang-v0.12.0) - 2026-02-03

### Other

- Rename minBuffer to jitter ([#894](https://github.com/moq-dev/moq/pull/894))
- Add support for multiple groups, and fetching them ([#877](https://github.com/moq-dev/moq/pull/877))
- Tweak a few small things the AI merge missed. ([#876](https://github.com/moq-dev/moq/pull/876))
- Remove Produce struct and simplify API ([#875](https://github.com/moq-dev/moq/pull/875))
- Close audio groups immediately. ([#870](https://github.com/moq-dev/moq/pull/870))
- CMAF passthrough attempt v3 ([#867](https://github.com/moq-dev/moq/pull/867))

## [0.11.0](https://github.com/moq-dev/moq/compare/hang-v0.10.0...hang-v0.11.0) - 2026-01-24

### Added

- *(hang)* add feature flags for third-party dependencies ([#854](https://github.com/moq-dev/moq/pull/854))

### Other

- Add a builder pattern for constructing clients/servers ([#862](https://github.com/moq-dev/moq/pull/862))
- Add #[non_exhaustive] to moq-native configuration. ([#850](https://github.com/moq-dev/moq/pull/850))
- bump mp4-atom to 0.10.0 ([#846](https://github.com/moq-dev/moq/pull/846))
- simplify match statements using let-else syntax ([#840](https://github.com/moq-dev/moq/pull/840))
- upgrade to Rust edition 2024 ([#838](https://github.com/moq-dev/moq/pull/838))

## [0.10.0](https://github.com/moq-dev/moq/compare/hang-v0.9.1...hang-v0.10.0) - 2026-01-10

### Added

- iroh support ([#794](https://github.com/moq-dev/moq/pull/794))

### Other

- Add generic time system with Timescale type ([#824](https://github.com/moq-dev/moq/pull/824))
- hev1 decoder ([#813](https://github.com/moq-dev/moq/pull/813))
- support WebSocket fallback for clients ([#812](https://github.com/moq-dev/moq/pull/812))
- Add Opus decoder ([#811](https://github.com/moq-dev/moq/pull/811))

## [0.9.1](https://github.com/moq-dev/moq/compare/hang-v0.9.0...hang-v0.9.1) - 2025-12-19

### Other

- Add HLS import module ([#789](https://github.com/moq-dev/moq/pull/789))

## [0.9.0](https://github.com/moq-dev/moq/compare/hang-v0.8.0...hang-v0.9.0) - 2025-12-18

### Other

- Revert the moq_lite changes. ([#787](https://github.com/moq-dev/moq/pull/787))
- libmoq consume API ([#777](https://github.com/moq-dev/moq/pull/777))

## [0.8.0](https://github.com/moq-dev/moq/compare/hang-v0.7.0...hang-v0.8.0) - 2025-12-13

### Other

- Use BufList for hang::Frame ([#769](https://github.com/moq-dev/moq/pull/769))
- Fix and over-optimize the H.264 annex.b import ([#766](https://github.com/moq-dev/moq/pull/766))
- Add extended AAC support for variable-length AudioSpecificConfig ([#756](https://github.com/moq-dev/moq/pull/756))
- kixelated -> moq-dev ([#749](https://github.com/moq-dev/moq/pull/749))
- Revamp the C API and have it use hang/import ([#732](https://github.com/moq-dev/moq/pull/732))
- Fix some deployment stuff. ([#747](https://github.com/moq-dev/moq/pull/747))
- Revamp hang imports: consolidate annexb/cmaf into import module ([#739](https://github.com/moq-dev/moq/pull/739))
- Make a proper Timestamp type to detect overflows. ([#735](https://github.com/moq-dev/moq/pull/735))

## [0.7.0](https://github.com/moq-dev/moq/compare/hang-v0.6.1...hang-v0.7.0) - 2025-11-26

### Fixed

- wait for the first keyframe before sending frames ([#673](https://github.com/moq-dev/moq/pull/673))

### Other

- Add initial C bindings for hang ([#722](https://github.com/moq-dev/moq/pull/722))
- Add support for multiple versions ([#711](https://github.com/moq-dev/moq/pull/711))
- Upgrade web-transport ([#680](https://github.com/moq-dev/moq/pull/680))
- Remove AI features (for now) ([#664](https://github.com/moq-dev/moq/pull/664))
- hang: Handle multiple TRUN boxes within one TRAF ([#647](https://github.com/moq-dev/moq/pull/647))

## [0.6.1](https://github.com/moq-dev/moq/compare/hang-v0.6.0...hang-v0.6.1) - 2025-10-25

### Other

- updated the following local packages: moq-lite, moq-native

## [0.6.0](https://github.com/moq-dev/moq/compare/hang-v0.5.5...hang-v0.6.0) - 2025-10-18

### Added

- *(hang)* add support for annexb import ([#611](https://github.com/moq-dev/moq/pull/611))

### Other

- Use MaybeSend and MaybeSync for WASM compatibility ([#615](https://github.com/moq-dev/moq/pull/615))
- Update the catalog to better support multiple renditions. ([#616](https://github.com/moq-dev/moq/pull/616))
- Move some examples into code. ([#596](https://github.com/moq-dev/moq/pull/596))

## [0.5.5](https://github.com/moq-dev/moq/compare/hang-v0.5.4...hang-v0.5.5) - 2025-09-22

### Other

- Skip erroring groups in TrackConsumer. ([#598](https://github.com/moq-dev/moq/pull/598))

## [0.5.4](https://github.com/moq-dev/moq/compare/hang-v0.5.3...hang-v0.5.4) - 2025-09-04

### Other

- update Cargo.toml dependencies

## [0.5.3](https://github.com/moq-dev/moq/compare/hang-v0.5.2...hang-v0.5.3) - 2025-08-12

### Other

- Revamp the Producer/Consumer API for moq_lite ([#516](https://github.com/moq-dev/moq/pull/516))

## [0.5.2](https://github.com/moq-dev/moq/compare/hang-v0.5.1...hang-v0.5.2) - 2025-07-31

### Other

- Styp ([#501](https://github.com/moq-dev/moq/pull/501))

## [0.5.1](https://github.com/moq-dev/moq/compare/hang-v0.5.0...hang-v0.5.1) - 2025-07-22

### Other

- Use a size prefix for messages. ([#489](https://github.com/moq-dev/moq/pull/489))

## [0.5.0](https://github.com/moq-dev/moq/compare/hang-v0.4.1...hang-v0.5.0) - 2025-07-19

### Other

- Revamp connection URLs, broadcast paths, and origins ([#472](https://github.com/moq-dev/moq/pull/472))

## [0.4.1](https://github.com/moq-dev/moq/compare/hang-v0.4.0...hang-v0.4.1) - 2025-07-16

### Other

- Remove hang-wasm and fix some minor things. ([#465](https://github.com/moq-dev/moq/pull/465))
- Some initally AI generated documentation. ([#457](https://github.com/moq-dev/moq/pull/457))

## [0.4.0](https://github.com/moq-dev/moq/compare/hang-v0.3.0...hang-v0.4.0) - 2025-06-20

### Other

- Fix misc bugs ([#430](https://github.com/moq-dev/moq/pull/430))

## [0.3.0](https://github.com/moq-dev/moq/compare/hang-v0.2.0...hang-v0.3.0) - 2025-06-03

### Other

- Add location tracks, fix some bugs, switch to nix ([#401](https://github.com/moq-dev/moq/pull/401))
- Revamp origin/announced ([#390](https://github.com/moq-dev/moq/pull/390))
- Move config to a separate field to match the specification. ([#387](https://github.com/moq-dev/moq/pull/387))

## [0.2.0](https://github.com/moq-dev/moq/compare/hang-v0.1.0...hang-v0.2.0) - 2025-05-21

### Other

- Split into Rust/Javascript halves and rebrand as moq-lite/hang ([#376](https://github.com/moq-dev/moq/pull/376))
