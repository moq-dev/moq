# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-msf-v0.22.2...moq-msf-v0.22.3) - 2026-12-26

### Added

- *(hang,msf)* limit a catalog to 1 MiB and 256 renditions ([#13228](https://github.com/moq-dev/moq/pull/13228))

### Fixed

- *(watch,msf,mux)* read MSF catalogs alike in Rust and JavaScript ([#13979](https://github.com/moq-dev/moq/pull/13979))
- *(msf)* refuse to write a catalog over the init data limit ([#13671](https://github.com/moq-dev/moq/pull/13671))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(rs)* consolidate the json, auth, watch, crypto, qmux and media library suites ([#13946](https://github.com/moq-dev/moq/pull/13946))
- *(msf)* expect the fuzz target's maxGroupDuration to round up ([#13672](https://github.com/moq-dev/moq/pull/13672))

### Changed

- Parsing refuses a catalog over 1 MiB (was 32 MiB) or 256 renditions, and `Catalog::to_json` refuses to write one.
- Parsing refuses a `null` where MSF defines an optional member, matching `@moq/msf`.
- Parsing and serializing refuse a `generatedAt`, `bitrate`, `mpeg2tsMuxRate`, `jitter`, or `delay` past 2^53 - 1, and an `mpeg2tsPcrPid` outside 1 to 8190.
- Serializing a `Catalog` refuses one resolving to over 32 MiB of init data summed across tracks, as parsing already did.

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-msf-v0.22.1...moq-msf-v0.22.2) - 2026-12-26

### Fixed

- *(moq-hls)* limit catalogs, and what includes and playlists list

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-msf-v0.22.0...moq-msf-v0.22.1) - 2026-12-20

### Added

- `Track::max_group_duration` carries the catalog's `maxGroupDuration` in milliseconds.

### Fixed

- Reject extensions that duplicate a reserved catalog root member during serialization.

## [0.5.2](https://github.com/moq-dev/moq/compare/moq-msf-v0.5.1...moq-msf-v0.5.2) - 2026-11-23

### Fixed

- *(msf)* keep the catalog byte limit private
- *(msf)* preserve catalogs with more than 64 entries
- *(msf)* bound catalog parsing before initRef expansion

## [0.5.1](https://github.com/moq-dev/moq/compare/moq-msf-v0.5.0...moq-msf-v0.5.1) - 2026-09-26

### Added

- *(moq-mux)* catalog delay measures cross-rendition encoder lateness ([#4170](https://github.com/moq-dev/moq/pull/4170))

## [0.5.0](https://github.com/moq-dev/moq/compare/moq-msf-v0.4.2...moq-msf-v0.5.0) - 2026-09-23

### Added

- *(json)* [**breaking**] Config means the same thing in json and binary ([#3718](https://github.com/moq-dev/moq/pull/3718))
- *(ffi)* [**breaking**] drop MoqCancel; Go cancels through context.Context ([#3723](https://github.com/moq-dev/moq/pull/3723))
- *(drafts)* specify the MPEG-TS catalog extension and carry it over MSF ([#3720](https://github.com/moq-dev/moq/pull/3720))

### Fixed

- *(msf)* compile the extension collision check in release builds

## [0.4.2](https://github.com/moq-dev/moq/compare/moq-msf-v0.4.1...moq-msf-v0.4.2) - 2026-09-01

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.4.1](https://github.com/moq-dev/moq/compare/moq-msf-v0.4.0...moq-msf-v0.4.1) - 2026-08-20

### Added

- *(hang)* signal stalled video renditions ([#2865](https://github.com/moq-dev/moq/pull/2865))

## [0.4.0](https://github.com/moq-dev/moq/compare/moq-msf-v0.3.1...moq-msf-v0.4.0) - 2026-07-22

### Other

- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(moq-msf)* [**breaking**] rename Catalog::to_string to to_json ([#2346](https://github.com/moq-dev/moq/pull/2346))
- Merge remote-tracking branch 'origin/main' into dev

### Changed

- Preserve draft-00 `generatedAt` and `isComplete` as version-neutral `Catalog` fields so broadcast termination can be represented.
- Mark `Catalog` as `#[non_exhaustive]` and add `Catalog::new` for external construction.

### Fixed

- Reject draft-01 tracks whose `initRef` points at a missing or unsupported `initDataList` entry instead of silently exposing `Track::init_data = None`.

## [0.3.1](https://github.com/moq-dev/moq/compare/moq-msf-v0.3.0...moq-msf-v0.3.1) - 2026-07-04

### Other

- [codex] Fix MSF catalog jitter compatibility ([#2020](https://github.com/moq-dev/moq/pull/2020))

## [0.3.0](https://github.com/moq-dev/moq/compare/moq-msf-v0.2.0...moq-msf-v0.3.0) - 2026-06-30

### Other

- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))

### Changed

- Track draft-ietf-moq-msf-01, with the wire format hidden behind the API. `Catalog` is now a version-agnostic snapshot (`{ tracks }`) and no longer exposes the wire `version` field. Parsing accepts draft-00 (numeric `version`, inline `initData`) and draft-01 (string `version`, root `initDataList` + per-track `initRef`); serializing always emits draft-01. Init data is resolved to inline `Track::init_data` on parse and hoisted into a deduplicated `initDataList` on serialize, so callers never touch the version or the init-data indirection.

## [0.2.0](https://github.com/moq-dev/moq/compare/moq-msf-v0.1.3...moq-msf-v0.2.0) - 2026-05-23

### Added

- Unified CMSF/Hang pipeline (cleanup of #1429) ([#1444](https://github.com/moq-dev/moq/pull/1444))

## [0.1.3](https://github.com/moq-dev/moq/compare/moq-msf-v0.1.2...moq-msf-v0.1.3) - 2026-04-19

### Other

- Add README files for Rust crates ([#1284](https://github.com/moq-dev/moq/pull/1284))

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-msf-v0.1.1...moq-msf-v0.1.2) - 2026-04-03

### Other

- Add moq-relay release workflow and Nix cache configuration ([#1178](https://github.com/moq-dev/moq/pull/1178))

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-msf-v0.1.0...moq-msf-v0.1.1) - 2026-03-13

### Other

- Set MSRV to 1.85 (edition 2024) ([#1083](https://github.com/moq-dev/moq/pull/1083))
