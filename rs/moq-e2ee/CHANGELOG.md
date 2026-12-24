# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.32](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.31...moq-e2ee-v0.0.32) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net

## [0.0.31](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.30...moq-e2ee-v0.0.31) - 2026-12-20

### Fixed

- Allow the last frame in the 32-bit sequence space to be sealed.

## [0.0.30](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.29...moq-e2ee-v0.0.30) - 2026-12-13

### Other

- updated the following local packages: moq-net

## [0.0.29](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.28...moq-e2ee-v0.0.29) - 2026-12-11

### Other

- updated the following local packages: moq-net

## [0.0.28](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.27...moq-e2ee-v0.0.28) - 2026-12-08

### Other

- head the shipped 0.22.0 changelog entries under their versions

## [0.0.27](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.26...moq-e2ee-v0.0.27) - 2026-12-06

### Changed

- Implement the finished profile `moq-e2ee-01`, which does not interoperate with `moq-e2ee-00`: keys and names bind the semantic broadcast name and the publisher's `moq_net::Identity`, each group and each run of `2^16` datagram timestamps has its own key, and the credential names its `Profile`.
- `Epoch` and `Error::Exhausted` are removed; the wrappers take moq-net's names and shapes (`track(name)?.subscribe(..)`, `track::Subscriber`, `Frame.payload`), and a datagram consumer counts its rejects in `rejected()` in place of `datagram::Event`.

### Added

- `generation::Producer::{produce, produce_datagrams}` and `generation::Consumer::{consume, consume_datagrams}` are public, protecting a track under a semantic name whatever its wire name.

## [0.0.26](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.25...moq-e2ee-v0.0.26) - 2026-11-23

### Other

- updated the following local packages: moq-net

## [0.0.25](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.24...moq-e2ee-v0.0.25) - 2026-11-11

### Other

- updated the following local packages: moq-net

## [0.0.24](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.23...moq-e2ee-v0.0.24) - 2026-11-08

### Other

- updated the following local packages: moq-net

## [0.0.23](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.22...moq-e2ee-v0.0.23) - 2026-11-06

### Other

- release
- release
- release
- release
- release
- release
- release
- release
- release
- release
- release

## [0.0.22](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.21...moq-e2ee-v0.0.22) - 2026-11-05

### Other

- updated the following local packages: moq-net

## [0.0.21](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.20...moq-e2ee-v0.0.21) - 2026-11-03

### Other

- updated the following local packages: moq-net

## [0.0.20](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.19...moq-e2ee-v0.0.20) - 2026-11-03

### Other

- updated the following local packages: kio, moq-net

## [0.0.19](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.18...moq-e2ee-v0.0.19) - 2026-10-30

### Other

- updated the following local packages: moq-net

## [0.0.18](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.17...moq-e2ee-v0.0.18) - 2026-10-28

### Other

- updated the following local packages: moq-net

## [0.0.17](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.16...moq-e2ee-v0.0.17) - 2026-10-22

### Other

- updated the following local packages: kio, moq-net

## [0.0.16](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.15...moq-e2ee-v0.0.16) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.0.15](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.14...moq-e2ee-v0.0.15) - 2026-10-16

### Other

- updated the following local packages: moq-net

## [0.0.14](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.13...moq-e2ee-v0.0.14) - 2026-10-14

### Other

- updated the following local packages: moq-net

## [0.0.13](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.12...moq-e2ee-v0.0.13) - 2026-10-13

### Other

- updated the following local packages: moq-net

## [0.0.12](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.11...moq-e2ee-v0.0.12) - 2026-10-11

### Other

- updated the following local packages: moq-net

## [0.0.11](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.10...moq-e2ee-v0.0.11) - 2026-10-05

### Other

- updated the following local packages: moq-net

## [0.0.10](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.9...moq-e2ee-v0.0.10) - 2026-10-03

### Other

- *(moxygen)* Moxygen compatibility ([#4253](https://github.com/moq-dev/moq/pull/4253))

## [0.0.9](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.8...moq-e2ee-v0.0.9) - 2026-09-30

### Other

- updated the following local packages: kio, moq-net

## [0.0.8](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.7...moq-e2ee-v0.0.8) - 2026-09-27

### Other

- updated the following local packages: moq-net

## [0.0.7](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.6...moq-e2ee-v0.0.7) - 2026-09-26

### Other

- updated the following local packages: kio, moq-net

## [0.0.6](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.5...moq-e2ee-v0.0.6) - 2026-09-26

### Other

- updated the following local packages: moq-net

## [0.0.5](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.4...moq-e2ee-v0.0.5) - 2026-09-25

### Other

- updated the following local packages: moq-net

## [0.0.4](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.3...moq-e2ee-v0.0.4) - 2026-09-25

### Other

- updated the following local packages: moq-net

## [0.0.3](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.2...moq-e2ee-v0.0.3) - 2026-09-25

### Other

- updated the following local packages: moq-net

## [0.0.2](https://github.com/moq-dev/moq/compare/moq-e2ee-v0.0.1...moq-e2ee-v0.0.2) - 2026-09-24

### Other

- updated the following local packages: moq-net

### Changed

- Profile `moq-e2ee-00`: every derivation is scoped to a publisher-minted `Epoch`, the last segment of the opaque broadcast path from `Credential::path`
- `Credential::new(credential::Config { context, kid, secret })` takes the application-owned secret; `Credential::generate`, `Pin`, and the profile argument are gone
- `Generation` replaces `Publication`: clones share per-track claims and nothing is process-global; `Name` replaces `PhysicalName`
- `track::Producer` refuses a sequence below the next allocated one before encryption; datagram plaintext is capped at `MAX_DATAGRAM_PLAINTEXT` (1160 bytes)
- Failed opens count against the key's invocation budget

### Removed

- Datagram retention and retransmission, the grouped duplicate window, the `catalog` module, and the stateless `protect`/`open`/`nonce`, HKDF, and raw key exports

## [0.0.1] - 2026-09-13

### Added

- `moq-e2ee-01` credential, physical names, track/domain keys, and AES-128-GCM protect/open
- Exclusive `Publication` and `track::Producer` / `track::Consumer` wrapping grouped-frame and datagram lifecycles
- Catalog JSON and DEFLATE-then-encrypt helpers
- Bounded duplicate windows (current plus previous group; 1024 datagram sequences)
