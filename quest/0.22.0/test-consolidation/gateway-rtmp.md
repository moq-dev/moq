# [M] Consolidate moq-rtmp tests

## Goal

Cut the repeated handshake, chunk, publish and dial cases in `rs/moq-rtmp` (3,608 test LoC, 83 tests, 2.36 slot-seconds on 2026-12-25) while every behavior they check stays checked.

Non-goals: chasing runtime, which is already low, or the full `0.24` rewrite ([strict-tests/media](/quest/0.24/strict-tests/media.md)).

## Plan

Decided 2026-12-25 (maintainer): ✅ split the four-crate gateway quest by crate, after `moq-srt` moved onto the simulated network in [moq-dev/moq#13920](https://github.com/moq-dev/moq/pull/13920) (rejected: one PR over every gateway).

- **No transport to migrate**: most tests already run over `tokio::io::duplex` on paused time. The gain is less code to read.
- **Tables**: merge the cases of `src/server.rs`'s `mod tests` and `src/dial.rs`'s `mod tests` that differ only in input into one ingest table and one dial table, moving each inline module to its own file as it is edited.
- **Keep** `connect_and_publish_logs_leak_no_credentials`, which guards credentials, and one plain TCP connection in each direction.
- Break the code each merged test covers and see it fail, one break at a time.

Report before and after test LoC, test count, slot-seconds and production coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Gateway and GStreamer tests stop waiting on real time](/quest/0.24/strict-tests/media.md) - later rewrite this shrinks
