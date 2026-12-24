# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-crypto-v0.22.1...moq-crypto-v0.22.2) - 2026-12-24

### Fixed

- *(auth)* judge a client certificate chain once, at the handshake (backport #13205)

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-crypto-v0.22.0...moq-crypto-v0.22.1) - 2026-12-20

### Added

- `moq_crypto::tls` provides shared TLS configuration, optional client certificate requests and on-demand certificate reloads.

### Fixed

- Reload certificates when the target of a symlink changes in another directory.
