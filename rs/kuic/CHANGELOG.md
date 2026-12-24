# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `SendStream::set_deadline` gives up a stream once what it has yet to send can't arrive in time: it resets with the deadline's own code instead of sending or retransmitting late data, and probes early for a lone tail while a retransmission can still make it. `Datagrams::send_by` drops a queued datagram the same way. `ConnectionStats::deadline` counts both.

## [0.1.3](https://github.com/moq-dev/moq/compare/kuic-v0.1.2...kuic-v0.1.3) - 2026-12-13

### Fixed

- *(kuic,net)* backport prioritized send admission ([#11411](https://github.com/moq-dev/moq/pull/11411)) and state-bounded route outbox ([#11413](https://github.com/moq-dev/moq/pull/11413))

## [0.1.2](https://github.com/moq-dev/moq/compare/kuic-v0.1.1...kuic-v0.1.2) - 2026-12-11

### Fixed

- *(kuic)* read CRYPTO data through rustls' read_hs_in_space ([#11260](https://github.com/moq-dev/moq/pull/11260))
- *(kongest)* clamp negative lost_prefix in Bbr3::inflight_at_loss ([#11064](https://github.com/moq-dev/moq/pull/11064))

## [0.1.1](https://github.com/moq-dev/moq/compare/kuic-v0.1.0...kuic-v0.1.1) - 2026-12-08

### Other

- updated the following local packages: kio, kongest
