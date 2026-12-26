# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.5](https://github.com/moq-dev/moq/compare/kongest-v0.1.4...kongest-v0.1.5) - 2026-12-26

### Fixed

- *(kongest)* do not read a stalled host as a capacity drop ([#14129](https://github.com/moq-dev/moq/pull/14129))
- *(kongest)* stop GoogCC subtracting one observation twice ([#14044](https://github.com/moq-dev/moq/pull/14044))
- *(kongest)* recover KBR's bandwidth after a collapsed link heals ([#13316](https://github.com/moq-dev/moq/pull/13316))
- *(kongest)* drop a Chrome viewer's bandwidth estimate promptly when its link slows ([#12826](https://github.com/moq-dev/moq/pull/12826))

### Other

- merge release into main and bump 0.22 patch versions
- *(kongest)* correct how fast KBR follows a lossless capacity drop ([#14148](https://github.com/moq-dev/moq/pull/14148))
- *(kongest)* replace white-box BBR3 and GCC tests with a black-box simulator ([#13915](https://github.com/moq-dev/moq/pull/13915))
- Step KBR down within a round of a lossless capacity drop ([#12726](https://github.com/moq-dev/moq/pull/12726))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))

## [0.1.4](https://github.com/moq-dev/moq/compare/kongest-v0.1.3...kongest-v0.1.4) - 2026-12-24

### Other

- updated the following local packages: kio

## [0.1.3](https://github.com/moq-dev/moq/compare/kongest-v0.1.2...kongest-v0.1.3) - 2026-12-20

### Added

- `bbr3::Config::kbr()` enables an RTT-based rate reduction when a live stream loses bandwidth without packet loss.

### Fixed

- BBR3 recovers from a collapsed pacing rate. GoogCC uses packet feedback for pacing from startup.

## [0.1.2](https://github.com/moq-dev/moq/compare/kongest-v0.1.1...kongest-v0.1.2) - 2026-12-11

### Fixed

- *(kongest)* clamp negative lost_prefix in Bbr3::inflight_at_loss ([#11064](https://github.com/moq-dev/moq/pull/11064))

## [0.1.1](https://github.com/moq-dev/moq/compare/kongest-v0.1.0...kongest-v0.1.1) - 2026-12-08

### Other

- updated the following local packages: kio
