# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.12](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.11...moq-gst-v0.22.12) - 2026-12-26

### Fixed

- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))
- *(tokio)* escape terminal control characters in log fields ([#13349](https://github.com/moq-dev/moq/pull/13349))

### Other

- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- Keep catalog rendition ID and move track on mid-recording decoder changes in Rust importers ([#13992](https://github.com/moq-dev/moq/pull/13992))
- Consolidate tests in moq-audio, moq-video, moq-transcode, and moq-gst ([#13932](https://github.com/moq-dev/moq/pull/13932))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- revert 0.22 release audit tooling bloat ([#13276](https://github.com/moq-dev/moq/pull/13276))
- Ship generated third-party notices in every native artifact ([#12325](https://github.com/moq-dev/moq/pull/12325))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))

## [0.22.11](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.10...moq-gst-v0.22.11) - 2026-12-26

### Other

- updated the following local packages: hang, moq-mux

## [0.22.10](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.9...moq-gst-v0.22.10) - 2026-12-25

### Other

- updated the following local packages: moq-mux

## [0.22.9](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.8...moq-gst-v0.22.9) - 2026-12-24

### Other

- updated the following local packages: moq-net, moq-tokio, hang, moq-mux

## [0.22.8](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.7...moq-gst-v0.22.8) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net, hang, moq-mux, moq-tokio

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.6...moq-gst-v0.22.7) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.5...moq-gst-v0.22.6) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.4...moq-gst-v0.22.5) - 2026-12-20

### Fixed

- Resume `moqsrc` after a redial without replaying groups.
- Create the catalog before announcing a new publication and report initial dial failures when notifications close.

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.3...moq-gst-v0.22.4) - 2026-12-13

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.2...moq-gst-v0.22.3) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-mux, moq-tokio, hang

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.1...moq-gst-v0.22.2) - 2026-12-08

### Other

- updated the following local packages: moq-net, hang, moq-tokio, kio, moq-mux

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-gst-v0.22.0...moq-gst-v0.22.1) - 2026-12-07

### Other

- updated the following local packages: moq-mux

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.28...moq-gst-v0.22.0) - 2026-12-06

### Changed

- `moqsink` shifts buffer timestamps onto the catalog's clock, so a run lands where its reference timestamp (or the pipeline clock) places it even on a clock fixed before the run.

## [0.4.28](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.27...moq-gst-v0.4.28) - 2026-11-23

### Other

- updated the following local packages: moq-net, hang, moq-tokio, moq-mux

## [0.4.27](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.26...moq-gst-v0.4.27) - 2026-11-15

### Other

- updated the following local packages: moq-tokio

## [0.4.26](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.25...moq-gst-v0.4.26) - 2026-11-11

### Other

- updated the following local packages: moq-net, moq-tokio, hang, moq-mux

## [0.4.25](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.24...moq-gst-v0.4.25) - 2026-11-08

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.24](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.23...moq-gst-v0.4.24) - 2026-11-07

### Other

- Republish so the GitHub release and Homebrew tarballs publish again. 0.4.21 to 0.4.23 published to crates.io, but their macOS Homebrew formula test hung, so their GitHub releases never published ([#8109](https://github.com/moq-dev/moq/pull/8109)). No code changes.

## [0.4.23](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.22...moq-gst-v0.4.23) - 2026-11-05

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.22](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.21...moq-gst-v0.4.22) - 2026-11-03

### Other

- updated the following local packages: moq-net, moq-tokio, hang, moq-mux

## [0.4.21](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.20...moq-gst-v0.4.21) - 2026-11-03

### Fixed

- *(gst)* install and smoke-test packaged plugins ([#5216](https://github.com/moq-dev/moq/pull/5216))

## [0.4.20](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.19...moq-gst-v0.4.20) - 2026-10-30

### Other

- updated the following local packages: moq-net, moq-mux, moq-tokio, hang

## [0.4.19](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.18...moq-gst-v0.4.19) - 2026-10-28

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.18](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.17...moq-gst-v0.4.18) - 2026-10-22

### Other

- backport main's benchmarks to release for before/after runs

## [0.4.17](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.16...moq-gst-v0.4.17) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.16](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.15...moq-gst-v0.4.16) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.15](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.14...moq-gst-v0.4.15) - 2026-10-14

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.14](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.13...moq-gst-v0.4.14) - 2026-10-13

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.13](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.12...moq-gst-v0.4.13) - 2026-10-11

### Fixed

- *(moq-mux)* configure H.265 from the SPS head when scuffle_h265 refuses the rest ([#4924](https://github.com/moq-dev/moq/pull/4924))

## [0.4.12](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.11...moq-gst-v0.4.12) - 2026-10-06

### Other

- updated the following local packages: moq-tokio

## [0.4.11](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.10...moq-gst-v0.4.11) - 2026-10-05

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.10](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.9...moq-gst-v0.4.10) - 2026-10-03

### Added

- *(tokio)* default QUIC idle timeout to 10s ([#4606](https://github.com/moq-dev/moq/pull/4606))

### Other

- publish only from release ([#4738](https://github.com/moq-dev/moq/pull/4738))

## [0.4.9](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.8...moq-gst-v0.4.9) - 2026-09-30

### Fixed

- *(gst)* recover from leading deltas and timestamp rewinds ([#4480](https://github.com/moq-dev/moq/pull/4480))
- *(moq-gst)* moqsrc waits for its session to end on stop ([#4416](https://github.com/moq-dev/moq/pull/4416))
- *(gst)* keep waiting for a keyframe after a header-only buffer ([#4356](https://github.com/moq-dev/moq/pull/4356))

### Other

- one rpm repo command that works on DNF4 and DNF5 ([#4567](https://github.com/moq-dev/moq/pull/4567))

## [0.4.8](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.7...moq-gst-v0.4.8) - 2026-09-27

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.7](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.6...moq-gst-v0.4.7) - 2026-09-26

### Added

- end a broadcast with close() in every language ([#4031](https://github.com/moq-dev/moq/pull/4031))
- *(mux)* forward importer discontinuities through publishers ([#4239](https://github.com/moq-dev/moq/pull/4239))

## [0.4.6](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.5...moq-gst-v0.4.6) - 2026-09-26

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.5](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.4...moq-gst-v0.4.5) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-mux, moq-tokio, hang

## [0.4.4](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.3...moq-gst-v0.4.4) - 2026-09-25

### Fixed

- *(moq-gst)* wait for the sink's reconnect loop to end on stop ([#4074](https://github.com/moq-dev/moq/pull/4074))

## [0.4.3](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.2...moq-gst-v0.4.3) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-mux, moq-tokio, hang

## [0.4.2](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.1...moq-gst-v0.4.2) - 2026-09-24

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.4.1](https://github.com/moq-dev/moq/compare/moq-gst-v0.4.0...moq-gst-v0.4.1) - 2026-09-23

### Other

- updated the following local packages: moq-tokio, hang, moq-mux

## [0.4.0](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.12...moq-gst-v0.4.0) - 2026-09-23

### Added

- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- [**breaking**] name every rate estimate estimated_*_rate
- *(net)* [**breaking**] name stats counter edges started and ended ([#3712](https://github.com/moq-dev/moq/pull/3712))
- *(tokio)* [**breaking**] rename ConnectionStatsReader to connection::Monitor ([#3705](https://github.com/moq-dev/moq/pull/3705))

### Fixed

- *(moq-gst)* Drain subscriptions whose track was removed from catalog ([#3864](https://github.com/moq-dev/moq/pull/3864))

### Other

- *(moq-gst)* decide the cancelled pump race instead of sleeping on it ([#3898](https://github.com/moq-dev/moq/pull/3898))
- Unify mux track and rendition ownership ([#3857](https://github.com/moq-dev/moq/pull/3857))
- *(quic)* [**breaking**] keep only the noq backend ([#3811](https://github.com/moq-dev/moq/pull/3811))
- *(tokio)* make API shapes type-safe ([#3816](https://github.com/moq-dev/moq/pull/3816))
- Merge origin/main into dev
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914

### Changed

- Track suffixes derive from the typed import format, so the suffix and the codec cannot disagree.
- `Presence` fields used by the sessions structure are `sessions_started` / `sessions_ended`; the GStreamer properties stay `started` / `ended`.

## [0.3.12](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.11...moq-gst-v0.3.12) - 2026-09-17

### Added

- *(moq-gst)* expose connection statistics ([#3679](https://github.com/moq-dev/moq/pull/3679))

## [0.3.11](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.10...moq-gst-v0.3.11) - 2026-09-13

### Other

- updated the following local packages: moq-net, moq-native, hang, moq-mux

## [0.3.10](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.9...moq-gst-v0.3.10) - 2026-09-09

### Fixed

- *(moq-net)* answer for a name the broadcast never served ([#3366](https://github.com/moq-dev/moq/pull/3366))

## [0.3.9](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.8...moq-gst-v0.3.9) - 2026-09-02

### Fixed

- *(packaging)* render nfpm environment variables ([#3340](https://github.com/moq-dev/moq/pull/3340))

## [0.3.8](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.7...moq-gst-v0.3.8) - 2026-09-01

### Added

- *(moq-gst)* expose sink-pad publication lifecycle ([#2998](https://github.com/moq-dev/moq/pull/2998))

### Fixed

- *(moq-gst)* keep one rendition's subscribe off the catalog loop ([#3130](https://github.com/moq-dev/moq/pull/3130))
- *(moq-gst)* tie the session's lifetime to the state transition ([#3101](https://github.com/moq-dev/moq/pull/3101))
- *(moq-gst)* let a flush restart a pad that already sent EOS ([#3104](https://github.com/moq-dev/moq/pull/3104))
- *(moq-gst)* scope a terminal session error to the session that earned it ([#3102](https://github.com/moq-dev/moq/pull/3102))

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.3.7](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.6...moq-gst-v0.3.7) - 2026-08-24

### Added

- *(moq-gst)* publish opaque application data tracks
- *(moq-gst)* let sink pads name the track they publish ([#2983](https://github.com/moq-dev/moq/pull/2983))

### Fixed

- *(moq-gst)* make startup properties READY-only ([#2982](https://github.com/moq-dev/moq/pull/2982))

### Other

- name release archives after their tag and publish SHA256SUMS ([#2995](https://github.com/moq-dev/moq/pull/2995))

## [0.3.6](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.5...moq-gst-v0.3.6) - 2026-08-20

### Other

- updated the following local packages: moq-mux

## [0.3.5](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.4...moq-gst-v0.3.5) - 2026-08-07

### Other

- drop Intel macOS release targets ([#2715](https://github.com/moq-dev/moq/pull/2715))

## [0.3.4](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.3...moq-gst-v0.3.4) - 2026-08-06

### Added

- fail-fast retries: jittered backoff bounded by time, not error type ([#2647](https://github.com/moq-dev/moq/pull/2647))

## [0.3.3](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.2...moq-gst-v0.3.3) - 2026-07-25

### Fixed

- *(opus)* propagate pre-skip and encoder controls ([#2492](https://github.com/moq-dev/moq/pull/2492))

## [0.3.2](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.1...moq-gst-v0.3.2) - 2026-07-24

### Other

- updated the following local packages: moq-mux

## [0.3.1](https://github.com/moq-dev/moq/compare/moq-gst-v0.3.0...moq-gst-v0.3.1) - 2026-07-23

### Other

- *(rust)* pin the toolchain and correct the MSRV claims ([#2462](https://github.com/moq-dev/moq/pull/2462))

## [0.3.0](https://github.com/moq-dev/moq/compare/moq-gst-v0.2.12...moq-gst-v0.3.0) - 2026-07-22

### Added

- *(net)* unannounce as soon as the last route detaches ([#2419](https://github.com/moq-dev/moq/pull/2419))
- *(moq-video)* [**breaking**] adapt the encoder bitrate to the congestion-control estimate ([#2303](https://github.com/moq-dev/moq/pull/2303))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- [**breaking**] pre-bump API polish across the release batch ([#2423](https://github.com/moq-dev/moq/pull/2423))
- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- *(hang)* [**breaking**] non_exhaustive catalog sections, shared container::track_info, hang draft catch-up ([#2341](https://github.com/moq-dev/moq/pull/2341))
- Merge branch 'main' into dev
- Merge branch 'main' into dev

## [0.2.12](https://github.com/moq-dev/moq/compare/moq-gst-v0.2.11...moq-gst-v0.2.12) - 2026-07-15

### Fixed

- *(moq-gst)* reconnect the moqsink publisher instead of dying on transport death ([#2240](https://github.com/moq-dev/moq/pull/2240))

## [0.2.11](https://github.com/moq-dev/moq/compare/moq-gst-v0.2.10...moq-gst-v0.2.11) - 2026-07-12

### Other

- updated the following local packages: moq-native

## [0.2.10](https://github.com/moq-dev/moq/compare/moq-gst-v0.2.9...moq-gst-v0.2.10) - 2026-07-04

### Added

- *(moq-mux,moq-gst)* MP3 support for MKV and GStreamer ([#1970](https://github.com/moq-dev/moq/pull/1970))

## [0.2.9](https://github.com/moq-dev/moq/compare/moq-gst-v0.2.8...moq-gst-v0.2.9) - 2026-06-30

### Other

- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))
- moqsink on a bare Element with direct (no-channel) writes ([#1893](https://github.com/moq-dev/moq/pull/1893))

## [0.2.8](https://github.com/moq-dev/moq/compare/moq-gst-v0.2.7...moq-gst-v0.2.8) - 2026-06-23

### Fixed

- *(moq-gst)* deterministic moqsrc pad names so CMAF playback works ([#1809](https://github.com/moq-dev/moq/pull/1809))

### Other

- split CLAUDE.md into per-directory guides ([#1846](https://github.com/moq-dev/moq/pull/1846))
- fix plugin license + broadcast-aligned timestamps ([#1808](https://github.com/moq-dev/moq/pull/1808))

## [0.2.7](https://github.com/moq-dev/moq/compare/moq-gst-v0.2.6...moq-gst-v0.2.7) - 2026-06-17

### Added

- *(hang)* add Catalog.Producer/Consumer wrapping @moq/json ([#1767](https://github.com/moq-dev/moq/pull/1767))

## [0.2.6](https://github.com/moq-dev/moq/compare/moq-gst-v0.2.5...moq-gst-v0.2.6) - 2026-06-16

### Other

- *(moq-gst)* moqsrc reconcile follow-ups ([#1647](https://github.com/moq-dev/moq/pull/1647)) ([#1683](https://github.com/moq-dev/moq/pull/1683))

## [0.2.5](https://github.com/moq-dev/moq/compare/moq-gst-v0.2.4...moq-gst-v0.2.5) - 2026-06-10

### Added

- *(hang,json,moq-mux)* generic catalog with application extensions ([#1658](https://github.com/moq-dev/moq/pull/1658))

### Fixed

- *(moq-relay)* classify malformed auth-API JSON as an upstream 502
- *(moq-gst)* stop moqsrc panicking on backwards timestamps; globally unique pad ids ([#1646](https://github.com/moq-dev/moq/pull/1646))
- *(moq-gst)* follow catalog updates dynamically in moqsrc ([#1627](https://github.com/moq-dev/moq/pull/1627))

### Other

- Revert accidental commit 24d25604 (moq-native connect/reconnect refactor)
- *(moq-gst)* pump moqsrc pads directly instead of bridging to glib ([#1633](https://github.com/moq-dev/moq/pull/1633))
- add VP8 and VP9 codec support ([#1632](https://github.com/moq-dev/moq/pull/1632))
- cross-compile all x86_64-darwin release artifacts on Apple Silicon ([#1623](https://github.com/moq-dev/moq/pull/1623))
