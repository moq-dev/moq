# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.33](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.32...moq-archive-v0.0.33) - 2026-12-26

### Added

- *(cli)* read MKV and FLV exports from the start unless --delay is set ([#13972](https://github.com/moq-dev/moq/pull/13972))
- *(hls)* play a recording, or any range of it, as VOD ([#13609](https://github.com/moq-dev/moq/pull/13609))
- *(archive)* serve metadata and ranged history without downloading media ([#13563](https://github.com/moq-dev/moq/pull/13563))
- *(archive)* list a growing archive only while it is read ([#12899](https://github.com/moq-dev/moq/pull/12899))

### Fixed

- *(net)* deliver every group a reader already holds, however late ([#13741](https://github.com/moq-dev/moq/pull/13741))
- *(moq-archive)* expire every piece of a split group that lost its head ([#13679](https://github.com/moq-dev/moq/pull/13679))
- *(archive)* end a completed recording's unfinished tracks cleanly ([#12989](https://github.com/moq-dev/moq/pull/12989))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- consolidate the hls, kixel-net, cli, archive and stats tests ([#13951](https://github.com/moq-dev/moq/pull/13951))
- *(moq-archive)* download the newest archived group only once it is read ([#13962](https://github.com/moq-dev/moq/pull/13962))
- *(moq-archive)* replace s3s with an axum S3 fake ([#13873](https://github.com/moq-dev/moq/pull/13873))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

### Changed

- A growing archive nobody reads is no longer listed: `Config::refresh` paces listing only while something reads the broadcast, and a reader arriving after a pause lists it at once and starts at the newest stored group. A track added while nobody reads appears with the next reader.
- A completed archive's track recorded without an end now drops just past its newest stored group rather than ending cleanly there: a read past it ends with `Error::Dropped`, while the track stays listed and its history stays served until the broadcast closes. A name the archive does not hold now fails its lookup with `NotFound`.

### Fixed

- A served track no longer reads as empty while its newest stored group is still being read, so a player or export waits for it instead of moving on without it.
- A completed archive's track recorded without an end ends cleanly just past its newest stored group again, rather than dropping there as 0.0.30 did, so a player plays out what is stored and then reports the end.
- A track that recorded its end, in a finished archive whose newest objects can't be read, serves the rest, and a read past them ends with the store's error, instead of every reader ending with it before any group.

## [0.0.32](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.31...moq-archive-v0.0.32) - 2026-12-24

### Fixed

- fixup! fix(net): accept the one-tick group overlap moq-cli 0.22.0-0.22.4 publishes (backport #13492)

## [0.0.31](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.30...moq-archive-v0.0.31) - 2026-12-24

### Fixed

- *(archive)* end a completed recording's unfinished tracks cleanly

### Fixed

- A completed archive's track recorded without an end ends cleanly just past its newest stored group again, rather than dropping there as 0.0.30 did, so a player plays out what is stored and then reports the end.

## [0.0.30](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.29...moq-archive-v0.0.30) - 2026-12-20

### Changed

- A completed archive's track recorded without an end now drops just past its newest stored group rather than ending cleanly there: a read past it ends with `Error::Dropped`, while the track stays listed and its history stays served until the broadcast closes. A name the archive does not hold now fails its lookup with `NotFound`.

## [0.0.29](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.28...moq-archive-v0.0.29) - 2026-12-13

### Other

- updated the following local packages: moq-net

## [0.0.28](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.27...moq-archive-v0.0.28) - 2026-12-11

### Other

- updated the following local packages: moq-net

## [0.0.27](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.26...moq-archive-v0.0.27) - 2026-12-08

### Other

- updated the following local packages: moq-net, kio

## [0.0.25](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.24...moq-archive-v0.0.25) - 2026-11-23

### Other

- updated the following local packages: moq-net

## [0.0.24](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.23...moq-archive-v0.0.24) - 2026-11-11

### Other

- updated the following local packages: moq-net

## [0.0.23](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.22...moq-archive-v0.0.23) - 2026-11-08

### Other

- updated the following local packages: moq-net

## [0.0.22](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.21...moq-archive-v0.0.22) - 2026-11-05

### Other

- updated the following local packages: moq-net

## [0.0.21](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.20...moq-archive-v0.0.21) - 2026-11-03

### Other

- updated the following local packages: moq-net

## [0.0.20](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.19...moq-archive-v0.0.20) - 2026-11-03

### Other

- updated the following local packages: moq-net

## [0.0.19](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.18...moq-archive-v0.0.19) - 2026-10-30

### Other

- updated the following local packages: moq-net

## [0.0.18](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.17...moq-archive-v0.0.18) - 2026-10-28

### Other

- updated the following local packages: moq-net

## [0.0.17](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.16...moq-archive-v0.0.17) - 2026-10-22

### Other

- updated the following local packages: moq-net

## [0.0.16](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.15...moq-archive-v0.0.16) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.0.15](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.14...moq-archive-v0.0.15) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.0.14](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.13...moq-archive-v0.0.14) - 2026-10-14

### Other

- updated the following local packages: moq-net

## [0.0.13](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.12...moq-archive-v0.0.13) - 2026-10-13

### Other

- updated the following local packages: moq-net

## [0.0.12](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.11...moq-archive-v0.0.12) - 2026-10-11

### Other

- updated the following local packages: moq-net

## [0.0.11](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.10...moq-archive-v0.0.11) - 2026-10-05

### Other

- updated the following local packages: moq-net

## [0.0.10](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.9...moq-archive-v0.0.10) - 2026-10-03

### Other

- updated the following local packages: moq-net

## [0.0.9](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.8...moq-archive-v0.0.9) - 2026-09-30

### Other

- updated the following local packages: moq-net

## [0.0.8](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.7...moq-archive-v0.0.8) - 2026-09-27

### Other

- updated the following local packages: moq-net

## [0.0.7](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.6...moq-archive-v0.0.7) - 2026-09-26

### Other

- updated the following local packages: moq-net

## [0.0.6](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.5...moq-archive-v0.0.6) - 2026-09-26

### Other

- updated the following local packages: moq-net

## [0.0.5](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.4...moq-archive-v0.0.5) - 2026-09-25

### Other

- updated the following local packages: moq-net

## [0.0.4](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.3...moq-archive-v0.0.4) - 2026-09-25

### Other

- updated the following local packages: moq-net

## [0.0.3](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.2...moq-archive-v0.0.3) - 2026-09-25

### Other

- updated the following local packages: moq-net

## [0.0.2](https://github.com/moq-dev/moq/compare/moq-archive-v0.0.1...moq-archive-v0.0.2) - 2026-09-24

### Other

- fill release doc gaps ([#4027](https://github.com/moq-dev/moq/pull/4027))

## [0.0.1](https://github.com/moq-dev/moq/releases/tag/moq-archive-v0.0.1) - 2026-09-23

### Added

- *(archive)* store versioned recording objects ([#3613](https://github.com/moq-dev/moq/pull/3613))

### Other

- *(archive)* [**breaking**] scope listing queries to recordings ([#3833](https://github.com/moq-dev/moq/pull/3833))
- *(archive)* [**breaking**] use inclusive group ranges ([#3829](https://github.com/moq-dev/moq/pull/3829))
