# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-stats-v0.22.6...moq-stats-v0.22.7) - 2026-12-26

### Added

- *(stats)* report the peak number of listed tracks per session ([#12728](https://github.com/moq-dev/moq/pull/12728))

### Fixed

- *(stats,relay)* finish a draining relay's stats once its accepted sessions leave ([#13432](https://github.com/moq-dev/moq/pull/13432))
- *(stats)* build a root view's tracks only while someone reads them ([#13313](https://github.com/moq-dev/moq/pull/13313))
- *(stats)* keep a path's bucket counters across adjacent lifetimes ([#12895](https://github.com/moq-dev/moq/pull/12895))
- *(net)* refuse control characters in published broadcast paths ([#12897](https://github.com/moq-dev/moq/pull/12897))

### Other

- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- consolidate the hls, kixel-net, cli, archive and stats tests ([#13951](https://github.com/moq-dev/moq/pull/13951))
- In-process observer for drained stats reports ([#13997](https://github.com/moq-dev/moq/pull/13997))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- Add limit refusal reason across moq-auth, moq-net, moq-relay, and stats ([#13501](https://github.com/moq-dev/moq/pull/13501))
- Count egress stats only for requests that are served ([#13494](https://github.com/moq-dev/moq/pull/13494))
- Prepare Phase 1 moq crates for wasm32-wasip1 ([#12760](https://github.com/moq-dev/moq/pull/12760))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-stats-v0.22.5...moq-stats-v0.22.6) - 2026-12-24

### Other

- updated the following local packages: moq-net, moq-json

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-stats-v0.22.4...moq-stats-v0.22.5) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net, moq-json

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-stats-v0.22.3...moq-stats-v0.22.4) - 2026-12-20

### Added

- Report publisher timeliness at relay ingest, viewer lag and dropped frames from peer acknowledgments, and distinct subscribing sessions.
- Publish relay session outcomes and count payload bytes separately from total bytes sent.

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-stats-v0.22.2...moq-stats-v0.22.3) - 2026-12-13

### Other

- updated the following local packages: moq-net, moq-json

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-stats-v0.22.1...moq-stats-v0.22.2) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-json

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-stats-v0.22.0...moq-stats-v0.22.1) - 2026-12-08

### Other

- updated the following local packages: moq-net, kio, moq-json

## [0.2.26](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.25...moq-stats-v0.2.26) - 2026-11-23

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.25](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.24...moq-stats-v0.2.25) - 2026-11-11

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.24](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.23...moq-stats-v0.2.24) - 2026-11-08

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.23](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.22...moq-stats-v0.2.23) - 2026-11-05

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.22](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.21...moq-stats-v0.2.22) - 2026-11-03

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.21](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.20...moq-stats-v0.2.21) - 2026-11-03

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.20](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.19...moq-stats-v0.2.20) - 2026-10-30

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.19](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.18...moq-stats-v0.2.19) - 2026-10-28

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.18](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.17...moq-stats-v0.2.18) - 2026-10-22

### Fixed

- *(bench)* drop moq-stats' unused criterion and run the tracked effect

### Other

- backport main's benchmarks to release for before/after runs

## [0.2.17](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.16...moq-stats-v0.2.17) - 2026-10-16

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.16](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.15...moq-stats-v0.2.16) - 2026-10-16

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.15](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.14...moq-stats-v0.2.15) - 2026-10-14

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.14](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.13...moq-stats-v0.2.14) - 2026-10-13

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.13](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.12...moq-stats-v0.2.13) - 2026-10-11

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.12](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.11...moq-stats-v0.2.12) - 2026-10-06

### Added

- *(stats)* linger an empty group broadcast before unannouncing it (backport #4871)

## [0.2.11](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.10...moq-stats-v0.2.11) - 2026-10-05

### Fixed

- *(stats)* start a producer's group numbers at the wall clock
- *(stats)* resume reclaimed tracks past the cached group floor ([#4739](https://github.com/moq-dev/moq/pull/4739))

## [0.2.10](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.9...moq-stats-v0.2.10) - 2026-10-03

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.9](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.8...moq-stats-v0.2.9) - 2026-09-30

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.8](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.7...moq-stats-v0.2.8) - 2026-09-27

### Fixed

- *(stats)* keep an idle path in the frame while its counters live ([#4299](https://github.com/moq-dev/moq/pull/4299))

## [0.2.7](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.6...moq-stats-v0.2.7) - 2026-09-26

### Added

- end a broadcast with close() in every language ([#4031](https://github.com/moq-dev/moq/pull/4031))

## [0.2.6](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.5...moq-stats-v0.2.6) - 2026-09-26

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.5](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.4...moq-stats-v0.2.5) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.4](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.3...moq-stats-v0.2.4) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.3](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.2...moq-stats-v0.2.3) - 2026-09-25

### Added

- *(net)* hide dot-named broadcasts from discovery (moq-lite-07) ([#4060](https://github.com/moq-dev/moq/pull/4060))

### Other

- *(json)* track the error path only when a snapshot decode fails ([#4019](https://github.com/moq-dev/moq/pull/4019))

## [0.2.2](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.1...moq-stats-v0.2.2) - 2026-09-24

### Other

- updated the following local packages: moq-net, moq-json

## [0.2.1](https://github.com/moq-dev/moq/compare/moq-stats-v0.2.0...moq-stats-v0.2.1) - 2026-09-23

### Other

- updated the following local packages: moq-json

## [0.2.0](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.11...moq-stats-v0.2.0) - 2026-09-23

### Added

- *(gateway)* [**breaking**] align embedding APIs ([#3818](https://github.com/moq-dev/moq/pull/3818))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(net)* [**breaking**] scope origins with any pattern union and report announce matches ([#3746](https://github.com/moq-dev/moq/pull/3746))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] announce prefixes on every wire; consumers read paths ([#3770](https://github.com/moq-dev/moq/pull/3770))
- *(net)* [**breaking**] one name per announce, request, and origin config concept ([#3725](https://github.com/moq-dev/moq/pull/3725))
- *(json)* [**breaking**] Config means the same thing in json and binary ([#3718](https://github.com/moq-dev/moq/pull/3718))
- *(net)* [**breaking**] name stats counter edges started and ended ([#3712](https://github.com/moq-dev/moq/pull/3712))

### Other

- allocation-free binary stats ([#3918](https://github.com/moq-dev/moq/pull/3918))
- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- *(net)* [**breaking**] drive time and cache cleanup explicitly ([#3825](https://github.com/moq-dev/moq/pull/3825))
- Merge origin/main into dev
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914

### Changed

- [**breaking**] Traffic and presence frames use `*_started` / `*_ended` (re-exported from moq-net) and still emit the previous `announced` / `*_closed` names for one release.

## [0.1.11](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.10...moq-stats-v0.1.11) - 2026-09-17

### Other

- updated the following local packages: moq-net, moq-json

## [0.1.10](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.9...moq-stats-v0.1.10) - 2026-09-13

### Other

- updated the following local packages: moq-net, moq-json

## [0.1.9](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.8...moq-stats-v0.1.9) - 2026-09-09

### Other

- updated the following local packages: moq-net, moq-json

## [0.1.8](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.7...moq-stats-v0.1.8) - 2026-09-02

### Other

- updated the following local packages: moq-net, moq-json

## [0.1.7](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.6...moq-stats-v0.1.7) - 2026-09-01

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.1.6](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.5...moq-stats-v0.1.6) - 2026-08-24

### Other

- updated the following local packages: moq-json

## [0.1.5](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.4...moq-stats-v0.1.5) - 2026-08-20

### Other

- updated the following local packages: moq-json

## [0.1.4](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.3...moq-stats-v0.1.4) - 2026-08-05

### Fixed

- *(moq-stats)* hold subscriptions for uncreated tier tracks open with zeros ([#2642](https://github.com/moq-dev/moq/pull/2642))

### Other

- *(rs)* clean up pedantic clippy warnings ([#2621](https://github.com/moq-dev/moq/pull/2621))

## [0.1.3](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.2...moq-stats-v0.1.3) - 2026-07-27

### Other

- updated the following local packages: moq-json

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.1...moq-stats-v0.1.2) - 2026-07-24

### Added

- *(moq-stats)* add aggregating Consumer folding per-node broadcasts ([#2476](https://github.com/moq-dev/moq/pull/2476))

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-stats-v0.1.0...moq-stats-v0.1.1) - 2026-07-23

### Other

- updated the following local packages: moq-json

## [0.1.0](https://github.com/moq-dev/moq/releases/tag/moq-stats-v0.1.0) - 2026-07-22

### Added

- *(net)* unannounce as soon as the last route detaches ([#2419](https://github.com/moq-dev/moq/pull/2419))
- *(net)* [**breaking**] extract stats publishing into moq-stats with compressed tracks ([#2380](https://github.com/moq-dev/moq/pull/2380))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- *(stats)* [**breaking**] collect traffic counters in the model layer ([#2427](https://github.com/moq-dev/moq/pull/2427))
- [**breaking**] pre-bump API polish across the release batch ([#2423](https://github.com/moq-dev/moq/pull/2423))
- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(stats)* [**breaking**] remove internal tier defaults ([#2411](https://github.com/moq-dev/moq/pull/2411))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
