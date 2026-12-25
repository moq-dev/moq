# [M] Consolidate moq-rtsp tests

## Goal

Cut the repetition and real waiting in `rs/moq-rtsp`'s client tests (2,263 test LoC, 72 tests, 7.86 slot-seconds on 2026-12-25) while every behavior they check stays checked.

Non-goals: replacing or forking `retina`, or the full `0.24` rewrite ([strict-tests/media](/quest/0.24/strict-tests/media.md)).

## Plan

Decided 2026-12-25 (maintainer): ✅ split the four-crate gateway quest by crate, after `moq-srt` moved onto the simulated network in [moq-dev/moq#13920](https://github.com/moq-dev/moq/pull/13920) (rejected: one PR over every gateway).

- **The sockets stay**: `retina` dials its own TCP connection, and the simulated network carries UDP only, so the tests keep calling `fake::Server` (`src/fake.rs`) on loopback.
- **Stop waiting on the host clock**: give the tests in `src/client/test.rs` that only wait for the sender-report deadline the `manual()` clock some of them already install, and advance it. Tests of arrival pace or a pause can't use it, because `retina` stamps each packet from the host clock: test `Stream::arrived` and `Stream::jumped` directly, as `check_pace` does, or leave them on host time.
- **Tables**: merge the tests of `src/client/test.rs` that differ only in codec, SDP or timestamps into tables over one fake-server script, and leave separate those with a sequence of their own.
- **Keep** `an_error_never_shows_a_query` and `an_error_never_shows_a_malformed_sdp`, which guard credentials.
- Break the code each merged test covers and see it fail, one break at a time.

Report before and after test LoC, test count, slot-seconds and production coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Gateway and GStreamer tests stop waiting on real time](/quest/0.24/strict-tests/media.md) - later rewrite this shrinks
