# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.7](https://github.com/moq-dev/moq/compare/kuic-v0.1.6...kuic-v0.1.7) - 2027-01-02

### Fixed

- *(kuic)* return connection credit for unsent bytes when a stream resets

### Other

- *(kuic)* expect reset streams to give back unsent credit

## [0.1.6](https://github.com/moq-dev/moq/compare/kuic-v0.1.5...kuic-v0.1.6) - 2026-12-24

### Fixed

- *(kuic)* evict only paused streams over unread data, and drain paced streams (backport #13479)

### Other

- Merge remote-tracking branch 'origin/release' into t3/backport-release-fixes
- *(kuic)* never resolve kuic beside a moq-net that doesn't pause unread streams

## [0.1.5](https://github.com/moq-dev/moq/compare/kuic-v0.1.4...kuic-v0.1.5) - 2026-12-24

### Fixed

- *(kuic)* bound reassembly, ACK and CID work by what a packet carries (backport #13204)
- *(kuic)* make connection phases move only forward (backport #13206)
- *(kuic)* give the mux idle timer one deadline (backport #13209)

## [0.1.4](https://github.com/moq-dev/moq/compare/kuic-v0.1.3...kuic-v0.1.4) - 2026-12-20

### Added

- Connections can open, validate and abandon additional paths when both peers negotiate multipath.
- Applications can set the maximum ACK delay and select congestion control per connection.

### Changed

- KBR is the default congestion controller. ACK frequency adapts to the congestion window.

### Fixed

- Move traffic off silent paths and keep outages out of the RTT estimate.
- Keep pending ACKs from displacing full datagrams.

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
