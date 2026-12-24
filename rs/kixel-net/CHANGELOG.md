# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.2](https://github.com/moq-dev/moq/compare/kixel-net-v0.1.1...kixel-net-v0.1.2) - 2026-12-24

### Fixed

- *(kuic)* evict only paused streams over unread data, and drain paced streams (backport #13479)

### Other

- Merge remote-tracking branch 'origin/release' into t3/backport-release-fixes

## [0.1.1](https://github.com/moq-dev/moq/compare/kixel-net-v0.1.0...kixel-net-v0.1.1) - 2026-12-24

### Other

- updated the following local packages: kio

## [0.1.0] - 2026-12-20

### Added

- Initial release with network paths, poll-based transport traits and a sans-IO path-vector router.
- The default `unsafe` feature enables fast inline path reads and `kio`'s lock-free log. The optional `async` feature adds runtime helpers and async wrappers.
