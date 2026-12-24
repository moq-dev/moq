# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
