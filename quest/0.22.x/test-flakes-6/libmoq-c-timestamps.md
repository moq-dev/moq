# [XS] Stabilize installed C timestamp fixture under delayed datagram delivery

## Goal

`rs/libmoq/c-tests/timestamps.c` reliably verifies exact datagram timestamp round-trip across the installed C ABI even under a >20 ms callback delay, without changing production expiry or adding a public clock override.

## Plan

Imported 2026-12-15 (maintainer pick; follow-up from [moq-dev/moq#11887](https://github.com/moq-dev/moq/pull/11887)). Culprit: [moq-dev/moq#10633](https://github.com/moq-dev/moq/pull/10633) introduced 20 ms datagram `MAX_AGE` expiry while `rs/libmoq/c-tests/timestamps.c:132-133` writes only one datagram and waits up to 10 s for `on_datagram` on the host clock.

- Reproduce the failure first by injecting a >20 ms delay before the callback thread reads or handles `on_datagram`, confirming `WAIT_FOR(&c, c.datagram)` times out after the single datagram expires.
- Update `rs/libmoq/c-tests/timestamps.c` to drive a live cadence of distinct 90 kHz timestamped datagrams (carrying each expected tick in its payload) until at least one arrives, bounded by the existing 10 s deadline. Because datagram tracks are intentionally lossy with 20 ms `MAX_AGE` and the installed C ABI exposes no public clock hook, feeding a live stream exercises the real lossy datagram contract rather than masking a flake with a retry under [test-flakes-6](/quest/0.22.x/test-flakes-6/README.md).
- Update `on_datagram` and teardown in `timestamps.c` so multiple delivered datagrams never overwrite an unfreed handle ID: validate each received datagram's exact 90 kHz timestamp against its payload and free every delivered handle cleanly.
- Keep production 20 ms `MAX_AGE` expiry unchanged, add no public clock override to `libmoq`, and preserve all existing raw frame, JSON, and invalid/NULL/unscaled timestamp assertions.

Public API: none. Wire: none.

## Closes

- [#12005](https://github.com/moq-dev/moq/issues/12005)
