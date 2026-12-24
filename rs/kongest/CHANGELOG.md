# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
