# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.7](https://github.com/moq-dev/moq/compare/qmux-v0.8.6...qmux-v0.8.7) - 2026-12-26

### Added

- *(qmux)* pace live session grants over TCP, TLS and WebSocket ([#12717](https://github.com/moq-dev/moq/pull/12717))

### Fixed

- *(kuic)* charge the send window for the memory it holds ([#13330](https://github.com/moq-dev/moq/pull/13330))
- *(kuic)* hold a stream slot until all its state is gone ([#13355](https://github.com/moq-dev/moq/pull/13355))
- *(net)* merge egress billing records per packet ([#13332](https://github.com/moq-dev/moq/pull/13332))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(cli,bench)* split the CLI guide per verb and the bench README per suite ([#14163](https://github.com/moq-dev/moq/pull/14163))
- *(rs)* consolidate the json, auth, watch, crypto, qmux and media library suites ([#13946](https://github.com/moq-dev/moq/pull/13946))
- Prepare Phase 1 moq crates for wasm32-wasip1 ([#12760](https://github.com/moq-dev/moq/pull/12760))

### Added

- `Session::pacer` exposes independent live send and receive limits on byte streams and WebSockets.

## [0.8.6](https://github.com/moq-dev/moq/compare/qmux-v0.8.5...qmux-v0.8.6) - 2026-12-24

### Other

- updated the following local packages: moq-net, kuic

## [0.8.5](https://github.com/moq-dev/moq/compare/qmux-v0.8.4...qmux-v0.8.5) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net, moq-crypto, kuic

## [0.8.4](https://github.com/moq-dev/moq/compare/qmux-v0.8.3...qmux-v0.8.4) - 2026-12-20

### Fixed

- Send FIN on macOS after a TCP peer closes its sending side.
- Reject subprotocols that end in a dot.

## [0.8.3](https://github.com/moq-dev/moq/compare/qmux-v0.8.2...qmux-v0.8.3) - 2026-12-13

### Other

- updated the following local packages: moq-net, kuic

## [0.8.2](https://github.com/moq-dev/moq/compare/qmux-v0.8.1...qmux-v0.8.2) - 2026-12-11

### Other

- updated the following local packages: moq-net, kuic

## [0.8.1](https://github.com/moq-dev/moq/compare/qmux-v0.8.0...qmux-v0.8.1) - 2026-12-08

### Other

- updated the following local packages: moq-net, kio, kuic
