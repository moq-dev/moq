# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-crypto-v0.22.2...moq-crypto-v0.22.3) - 2026-12-26

### Added

- *(relay)* warn on expired TLS certificates and expose cert metrics ([#13092](https://github.com/moq-dev/moq/pull/13092))
- *(cli)* group help, explain startup failures and reuse relay certificate pairs ([#13105](https://github.com/moq-dev/moq/pull/13105))

### Fixed

- *(crypto)* end an unrooted certificate chain with its leaf ([#13677](https://github.com/moq-dev/moq/pull/13677))
- *(auth)* judge a client certificate chain once, at the handshake ([#13205](https://github.com/moq-dev/moq/pull/13205))

### Other

- merge release into main and bump 0.22 patch versions
- *(crypto)* replace x509-parser with x509-cert ([#14126](https://github.com/moq-dev/moq/pull/14126))
- *(rs)* consolidate the json, auth, watch, crypto, qmux and media library suites ([#13946](https://github.com/moq-dev/moq/pull/13946))
- Add native Service::Stream unicast forwarding to kixel-net and opt-in moq-relay ([#13303](https://github.com/moq-dev/moq/pull/13303))

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-crypto-v0.22.1...moq-crypto-v0.22.2) - 2026-12-24

### Fixed

- *(auth)* judge a client certificate chain once, at the handshake (backport #13205)

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-crypto-v0.22.0...moq-crypto-v0.22.1) - 2026-12-20

### Added

- `moq_crypto::tls` provides shared TLS configuration, optional client certificate requests and on-demand certificate reloads.

### Fixed

- Reload certificates when the target of a symlink changes in another directory.
