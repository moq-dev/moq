# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.4](https://github.com/moq-dev/moq/compare/kuic-sock-v0.1.3...kuic-sock-v0.1.4) - 2026-12-26

### Added

- *(moq-uring)* one UDP port for QUIC, WebRTC, and SRT on io_uring ([#13565](https://github.com/moq-dev/moq/pull/13565))
- *(srt)* serve SRT on the QUIC port's demux, and abort silent ingests ([#13042](https://github.com/moq-dev/moq/pull/13042))

### Fixed

- *(kuic-sock)* report IPv4 senders as mapped on every dual-stack socket ([#14117](https://github.com/moq-dev/moq/pull/14117))
- *(kuic-sock)* halt GSO and ECN only when they caused the failure ([#13210](https://github.com/moq-dev/moq/pull/13210))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(rs)* consolidate the json, auth, watch, crypto, qmux and media library suites ([#13946](https://github.com/moq-dev/moq/pull/13946))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))

## [0.1.3](https://github.com/moq-dev/moq/compare/kuic-sock-v0.1.2...kuic-sock-v0.1.3) - 2026-12-24

### Fixed

- *(kuic-sock)* halt GSO and ECN only when they caused the failure (backport #13210)

## [0.1.2](https://github.com/moq-dev/moq/compare/kuic-sock-v0.1.1...kuic-sock-v0.1.2) - 2026-12-20

### Added

- `DialPolicy` lets clients restrict outgoing connections to public IP addresses.

### Fixed

- Dual-stack sockets can obtain an ephemeral port even when IPv6 sockets occupy a run of ports.

## [0.1.1](https://github.com/moq-dev/moq/compare/kuic-sock-v0.1.0...kuic-sock-v0.1.1) - 2026-12-08

### Other

- updated the following local packages: kio
