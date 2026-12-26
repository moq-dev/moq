# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-json-v0.22.6...moq-json-v0.22.7) - 2026-12-26

### Added

- *(json)* bound snapshot consumers at 32 MiB and size deltas incrementally ([#14186](https://github.com/moq-dev/moq/pull/14186))
- *(json)* bound JS snapshots with maxSize and refuse a null window start in Rust ([#13868](https://github.com/moq-dev/moq/pull/13868))
- *(hang,msf)* limit a catalog to 1 MiB and 256 renditions ([#13228](https://github.com/moq-dev/moq/pull/13228))
- *(net)* at_or_after moves a clock timestamp past the newest group ([#13097](https://github.com/moq-dev/moq/pull/13097))

### Fixed

- *(net)* deliver every group a reader already holds, however late ([#13741](https://github.com/moq-dev/moq/pull/13741))
- *(json)* walk an object once per merge patch ([#13733](https://github.com/moq-dev/moq/pull/13733))
- *(json)* refuse duplicate keys in every encoder ([#13691](https://github.com/moq-dev/moq/pull/13691))
- *(json)* a window consumer resyncs after a frame that fails to decode ([#13683](https://github.com/moq-dev/moq/pull/13683))
- *(json)* read a lost newest snapshot group again ([#13524](https://github.com/moq-dev/moq/pull/13524))
- revert unreleased 0.22 audit APIs and internalize cluster reset key ([#13279](https://github.com/moq-dev/moq/pull/13279))

### Other

- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(rs)* consolidate the json, auth, watch, crypto, qmux and media library suites ([#13946](https://github.com/moq-dev/moq/pull/13946))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- Expose @moq/watch Sync playout wait and live delay window on Json.Snapshot.Consumer ([#12676](https://github.com/moq-dev/moq/pull/12676))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-json-v0.22.5...moq-json-v0.22.6) - 2026-12-24

### Other

- updated the following local packages: moq-net

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-json-v0.22.4...moq-json-v0.22.5) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-json-v0.22.3...moq-json-v0.22.4) - 2026-12-20

### Changed

- Snapshot rollover now serializes once and folds in the patch.

### Fixed

- Deleting a member with a merge patch preserves the order of the remaining members.

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-json-v0.22.2...moq-json-v0.22.3) - 2026-12-13

### Other

- updated the following local packages: moq-net

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-json-v0.22.1...moq-json-v0.22.2) - 2026-12-11

### Added

- *(net)* cap compressed frames like plain ones and inflate as a bounded stream ([#10884](https://github.com/moq-dev/moq/pull/10884))

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-json-v0.22.0...moq-json-v0.22.1) - 2026-12-08

### Other

- updated the following local packages: moq-net, kio

## [0.5.22](https://github.com/moq-dev/moq/compare/moq-json-v0.5.21...moq-json-v0.5.22) - 2026-11-23

### Other

- updated the following local packages: moq-net

## [0.5.21](https://github.com/moq-dev/moq/compare/moq-json-v0.5.20...moq-json-v0.5.21) - 2026-11-11

### Other

- updated the following local packages: moq-net

## [0.5.20](https://github.com/moq-dev/moq/compare/moq-json-v0.5.19...moq-json-v0.5.20) - 2026-11-08

### Other

- updated the following local packages: moq-net

## [0.5.19](https://github.com/moq-dev/moq/compare/moq-json-v0.5.18...moq-json-v0.5.19) - 2026-11-05

### Other

- updated the following local packages: moq-net

## [0.5.18](https://github.com/moq-dev/moq/compare/moq-json-v0.5.17...moq-json-v0.5.18) - 2026-11-03

### Other

- updated the following local packages: moq-net

## [0.5.17](https://github.com/moq-dev/moq/compare/moq-json-v0.5.16...moq-json-v0.5.17) - 2026-11-03

### Other

- updated the following local packages: kio, moq-net

## [0.5.16](https://github.com/moq-dev/moq/compare/moq-json-v0.5.15...moq-json-v0.5.16) - 2026-10-30

### Other

- updated the following local packages: moq-net

## [0.5.15](https://github.com/moq-dev/moq/compare/moq-json-v0.5.14...moq-json-v0.5.15) - 2026-10-28

### Other

- updated the following local packages: moq-net

## [0.5.14](https://github.com/moq-dev/moq/compare/moq-json-v0.5.13...moq-json-v0.5.14) - 2026-10-22

### Fixed

- *(json)* bound compressed snapshot state from a peer (release backport) ([#6360](https://github.com/moq-dev/moq/pull/6360))

## [0.5.13](https://github.com/moq-dev/moq/compare/moq-json-v0.5.12...moq-json-v0.5.13) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.5.12](https://github.com/moq-dev/moq/compare/moq-json-v0.5.11...moq-json-v0.5.12) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.5.11](https://github.com/moq-dev/moq/compare/moq-json-v0.5.10...moq-json-v0.5.11) - 2026-10-14

### Other

- updated the following local packages: moq-net

## [0.5.10](https://github.com/moq-dev/moq/compare/moq-json-v0.5.9...moq-json-v0.5.10) - 2026-10-13

### Other

- updated the following local packages: moq-net

## [0.5.9](https://github.com/moq-dev/moq/compare/moq-json-v0.5.8...moq-json-v0.5.9) - 2026-10-11

### Other

- updated the following local packages: moq-net

## [0.5.8](https://github.com/moq-dev/moq/compare/moq-json-v0.5.7...moq-json-v0.5.8) - 2026-10-05

### Other

- updated the following local packages: moq-net

## [0.5.7](https://github.com/moq-dev/moq/compare/moq-json-v0.5.6...moq-json-v0.5.7) - 2026-10-03

### Fixed

- *(json)* bound decoded snapshots and accumulated patches ([#4632](https://github.com/moq-dev/moq/pull/4632))

## [0.5.6](https://github.com/moq-dev/moq/compare/moq-json-v0.5.5...moq-json-v0.5.6) - 2026-09-30

### Fixed

- *(net)* keep an aborted track's finished groups, expire ended tracks ([#4378](https://github.com/moq-dev/moq/pull/4378))

### Other

- *(json)* prove the Rust snapshot gate measures the encoded delta ([#4462](https://github.com/moq-dev/moq/pull/4462))

## [0.5.5](https://github.com/moq-dev/moq/compare/moq-json-v0.5.4...moq-json-v0.5.5) - 2026-09-27

### Added

- *(mux)* detect delay and jitter on JSON and binary tracks ([#4270](https://github.com/moq-dev/moq/pull/4270))

## [0.5.4](https://github.com/moq-dev/moq/compare/moq-json-v0.5.3...moq-json-v0.5.4) - 2026-09-26

### Other

- updated the following local packages: kio, moq-net

## [0.5.3](https://github.com/moq-dev/moq/compare/moq-json-v0.5.2...moq-json-v0.5.3) - 2026-09-26

### Other

- updated the following local packages: moq-net

## [0.5.2](https://github.com/moq-dev/moq/compare/moq-json-v0.5.1...moq-json-v0.5.2) - 2026-09-25

### Other

- updated the following local packages: moq-net

## [0.5.1](https://github.com/moq-dev/moq/compare/moq-json-v0.5.0...moq-json-v0.5.1) - 2026-09-25

### Other

- *(json)* skip unchanged root entries in the snapshot diff ([#4020](https://github.com/moq-dev/moq/pull/4020))

## [0.5.0](https://github.com/moq-dev/moq/compare/moq-json-v0.4.2...moq-json-v0.5.0) - 2026-09-25

### Fixed

- *(moq-json)* reject trailing data after a window frame ([#4029](https://github.com/moq-dev/moq/pull/4029))

### Other

- *(json)* track the error path only when a snapshot decode fails ([#4019](https://github.com/moq-dev/moq/pull/4019))
- *(moq-json)* track the window decode path only to explain a failure ([#4028](https://github.com/moq-dev/moq/pull/4028))

## [0.4.2](https://github.com/moq-dev/moq/compare/moq-json-v0.4.1...moq-json-v0.4.2) - 2026-09-24

### Other

- updated the following local packages: moq-net

## [0.4.1](https://github.com/moq-dev/moq/compare/moq-json-v0.4.0...moq-json-v0.4.1) - 2026-09-23

### Added

- *(ffi)* add a TrackDemand handle and expose demand() on JSON producers ([#3949](https://github.com/moq-dev/moq/pull/3949))

## [0.4.0](https://github.com/moq-dev/moq/compare/moq-json-v0.3.12...moq-json-v0.4.0) - 2026-09-23

### Added

- *(json)* edit a snapshot value through a closure ([#3889](https://github.com/moq-dev/moq/pull/3889))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- [**breaking**] borrow publisher finish so abort can still run ([#3714](https://github.com/moq-dev/moq/pull/3714))
- *(json)* [**breaking**] Config means the same thing in json and binary ([#3718](https://github.com/moq-dev/moq/pull/3718))

### Fixed

- *(moq-json)* a lost snapshot group is not fatal ([#3907](https://github.com/moq-dev/moq/pull/3907))
- *(moq-json)* a snapshot edit fails on a shape mismatch instead of seeding a default ([#3874](https://github.com/moq-dev/moq/pull/3874))

### Other

- *(json)* bound snapshot update allocations ([#3929](https://github.com/moq-dev/moq/pull/3929))
- *(json)* skip the snapshot baseline parse when deltas are disabled ([#3916](https://github.com/moq-dev/moq/pull/3916))
- Merge origin/main into dev
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914

### Changed

- [**breaking**] Codec options are `Config` in snapshot and stream. Track-owning options are
  `producer::Config` / `consumer::Config`. `compression` is a `Compression` enum (`None` / `Deflate`)
  instead of a `bool`, and `with_compression` is gone.

- [**breaking**] `window::Producer::finish` borrows (`&mut self`) instead of consuming, matching
  snapshot and stream, so the handle stays usable after a clean end.
- [**breaking**] `snapshot::Producer::lock` is now `modify` and returns a `Result`, refusing a closed
  track. A guard that fails to publish on drop aborts the track with the error instead of logging a
  warning, so consumers and the next `modify` both see it. `Guard::commit` is unchanged and leaves
  the track open on failure. A panic while a guard is held discards the in-flight edit.

### Added

- `snapshot::Producer::abort` closes the track with an error, like `moq_net::track::Producer::abort`.

## [0.3.12](https://github.com/moq-dev/moq/compare/moq-json-v0.3.11...moq-json-v0.3.12) - 2026-09-17

### Other

- updated the following local packages: moq-net

## [0.3.11](https://github.com/moq-dev/moq/compare/moq-json-v0.3.10...moq-json-v0.3.11) - 2026-09-13

### Other

- updated the following local packages: kio, moq-net

## [0.3.10](https://github.com/moq-dev/moq/compare/moq-json-v0.3.9...moq-json-v0.3.10) - 2026-09-09

### Other

- updated the following local packages: kio, moq-net

## [0.3.9](https://github.com/moq-dev/moq/compare/moq-json-v0.3.8...moq-json-v0.3.9) - 2026-09-02

### Other

- updated the following local packages: moq-net

## [0.3.8](https://github.com/moq-dev/moq/compare/moq-json-v0.3.7...moq-json-v0.3.8) - 2026-09-01

### Other

- *(rs)* simplify poll propagation ([#3307](https://github.com/moq-dev/moq/pull/3307))

## [0.3.7](https://github.com/moq-dev/moq/compare/moq-json-v0.3.6...moq-json-v0.3.7) - 2026-09-01

### Added

- *(json)* add a sliding-window mode ([#3168](https://github.com/moq-dev/moq/pull/3168))

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.3.6](https://github.com/moq-dev/moq/compare/moq-json-v0.3.5...moq-json-v0.3.6) - 2026-08-26

### Other

- updated the following local packages: moq-net

## [0.3.5](https://github.com/moq-dev/moq/compare/moq-json-v0.3.4...moq-json-v0.3.5) - 2026-08-24

### Other

- updated the following local packages: kio

## [0.3.4](https://github.com/moq-dev/moq/compare/moq-json-v0.3.3...moq-json-v0.3.4) - 2026-08-20

### Other

- *(kio)* dedup waiter registration so Park can reuse a parked waiter ([#2905](https://github.com/moq-dev/moq/pull/2905))

## [0.3.3](https://github.com/moq-dev/moq/compare/moq-json-v0.3.2...moq-json-v0.3.3) - 2026-08-05

### Added

- *(json)* split the codec out of the track for both modes ([#2636](https://github.com/moq-dev/moq/pull/2636))

### Fixed

- *(moq-stats)* hold subscriptions for uncreated tier tracks open with zeros ([#2642](https://github.com/moq-dev/moq/pull/2642))

### Other

- *(rs)* clean up pedantic clippy warnings ([#2621](https://github.com/moq-dev/moq/pull/2621))

## [0.3.2](https://github.com/moq-dev/moq/compare/moq-json-v0.3.1...moq-json-v0.3.2) - 2026-07-27

### Fixed

- *(hang)* reject a non-hex catalog description instead of misreading it ([#2516](https://github.com/moq-dev/moq/pull/2516))

## [0.3.1](https://github.com/moq-dev/moq/compare/moq-json-v0.3.0...moq-json-v0.3.1) - 2026-07-23

### Other

- *(rust)* pin the toolchain and correct the MSRV claims ([#2462](https://github.com/moq-dev/moq/pull/2462))

## [0.3.0](https://github.com/moq-dev/moq/compare/moq-json-v0.2.0...moq-json-v0.3.0) - 2026-07-22

### Added

- *(net)* [**breaking**] extract stats publishing into moq-stats with compressed tracks ([#2380](https://github.com/moq-dev/moq/pull/2380))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(net)* remove implicit frame timestamp helpers ([#2232](https://github.com/moq-dev/moq/pull/2232))
- Merge origin/main into dev

## [0.2.0](https://github.com/moq-dev/moq/compare/moq-json-v0.1.2...moq-json-v0.2.0) - 2026-07-12

### Other

- split into snapshot/stream modules and expose JSON tracks through moq-ffi/libmoq ([#2196](https://github.com/moq-dev/moq/pull/2196))

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-json-v0.1.1...moq-json-v0.1.2) - 2026-07-09

### Other

- Per-track timeline index for each media track ([#2109](https://github.com/moq-dev/moq/pull/2109))

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-json-v0.1.0...moq-json-v0.1.1) - 2026-06-30

### Other

- *(moq-json)* generate merge patches with a diffing serializer (+ benchmark) ([#1912](https://github.com/moq-dev/moq/pull/1912))
- *(moq-json)* gate group rolls on already-written deltas ([#1909](https://github.com/moq-dev/moq/pull/1909))

## [0.0.4](https://github.com/moq-dev/moq/compare/moq-json-v0.0.3...moq-json-v0.0.4) - 2026-06-17

### Added

- *(json)* default delta_ratio to 8, count only delta bytes ([#1765](https://github.com/moq-dev/moq/pull/1765))

## [0.0.3](https://github.com/moq-dev/moq/compare/moq-json-v0.0.2...moq-json-v0.0.3) - 2026-06-16

### Other

- updated the following local packages: kio

## [0.0.2](https://github.com/moq-dev/moq/compare/moq-json-v0.0.1...moq-json-v0.0.2) - 2026-06-10

### Added

- *(hang,json,moq-mux)* generic catalog with application extensions ([#1658](https://github.com/moq-dev/moq/pull/1658))

### Fixed

- *(moq-mux)* keep catalog Consumer Clone + stable FramedFormat discriminants ([#1661](https://github.com/moq-dev/moq/pull/1661))
