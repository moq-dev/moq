# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.13](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.12...moq-rtsp-v0.0.13) - 2026-12-26

### Added

- *(net,mux)* bound the live tracks one ingested publisher holds ([#12886](https://github.com/moq-dev/moq/pull/12886))

### Fixed

- *(rtsp)* keep retina from acting on or logging server-supplied URLs ([#13314](https://github.com/moq-dev/moq/pull/13314))

### Other

- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(rtsp)* consolidate the client tests onto a manual clock ([#14120](https://github.com/moq-dev/moq/pull/14120))
- *(rtsp)* pace live frames until the catalog appears ([#14032](https://github.com/moq-dev/moq/pull/14032))
- Preserve catalog entries on clean shutdown in RTSP ingest and libmoq ([#13995](https://github.com/moq-dev/moq/pull/13995))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Benchmark moq-rtmp, moq-srt (on simulated UDP), and moq-rtsp TCP ingest on swole ([#12711](https://github.com/moq-dev/moq/pull/12711))
- *(moq-rtsp)* fuzz camera-controlled DESCRIBE SDP and SETUP/PLAY responses ([#12706](https://github.com/moq-dev/moq/pull/12706))

## [0.0.12](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.11...moq-rtsp-v0.0.12) - 2026-12-26

### Other

- updated the following local packages: hang, moq-mux

## [0.0.11](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.10...moq-rtsp-v0.0.11) - 2026-12-25

### Other

- updated the following local packages: moq-mux

## [0.0.10](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.9...moq-rtsp-v0.0.10) - 2026-12-24

### Other

- updated the following local packages: moq-net, moq-tokio, hang, moq-mux

## [0.0.9](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.8...moq-rtsp-v0.0.9) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net, hang, moq-mux, moq-tokio

## [0.0.8](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.7...moq-rtsp-v0.0.8) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.0.7](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.6...moq-rtsp-v0.0.7) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.0.6](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.5...moq-rtsp-v0.0.6) - 2026-12-20

### Added

- Pull camera media on demand and resume on the catalog clock.

### Fixed

- Bound replay clocks and preserve shared capture offsets across tracks.

## [0.0.5](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.4...moq-rtsp-v0.0.5) - 2026-12-13

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-tokio

## [0.0.4](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.3...moq-rtsp-v0.0.4) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-mux, moq-tokio, hang

## [0.0.3](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.2...moq-rtsp-v0.0.3) - 2026-12-08

### Other

- updated the following local packages: moq-net, hang, moq-tokio, kio, moq-mux

## [0.0.2](https://github.com/moq-dev/moq/compare/moq-rtsp-v0.0.1...moq-rtsp-v0.0.2) - 2026-12-07

### Other

- updated the following local packages: moq-mux
