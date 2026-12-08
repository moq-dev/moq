# [S] Flip moq-archive writers to emit v3 declared-skip records

## Goal

Once v3-capable `moq-archive` readers from [moq-archive-meta-reads](/quest/0.22.x-later/moq-archive-meta-reads.md) have shipped in a prior release, flip `moq-archive::Producer` to persist publisher-declared skips (`SUBSCRIBE_SKIP`, queried via `track::Ordered::is_skipped` or an additive opt-in skip notification rather than changing `Ordered::Item`) as version 3 archive records, including small write-once metadata-only records when a skip arrives after the flush timer already wrote a group's last media frame, and prove end-to-end skip replay.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split the contract/writer-flip half of `moq-archive` v3 skips out of [hls-archive-vod](/quest/m3/hls-archive-vod.md) into `m4` so v3 decoding ships at least one release before writers emit v3 objects (preventing deployed `0.22.0` readers from hitting `Error::Version(3)`).

Steps:
- Detect publisher-declared skips in `moq-archive::Producer` using `track::Ordered::is_skipped` between consecutive groups and at track end (adding an opt-in poll/query on `track::Subscriber`/`Ordered` if live wakeups for trailing skips before track end are needed, without extending `Ordered::Item`) and write v3 skip entries in archive objects (writing a small metadata-only v3 record if a skip arrives after the last media object flushed).
- Add an end-to-end archive record + replay test (including in `rs/moq-hls/src/export/archive_tests.rs`) proving a skip arriving after the last media object was written replays as a skip via `Producer::skip_groups`.
- Note the v2-reader compatibility boundary in `rs/moq-archive/MIGRATE.md` / PR `## Impact`.

Public API: none. Stored format: flips `moq-archive::Producer` from v2 to v3 skip records (requires readers upgraded past `moq-archive-meta-reads.md`, or a fresh archive prefix). Wire: none.

## Parked

- until a release containing [moq-archive-meta-reads](/quest/0.22.x-later/moq-archive-meta-reads.md) (v3 decoding) has shipped and deployed readers upgraded - expand-before-contract safety so live `0.22.0` readers never fail with `Error::Version(3)`

## Required

- [moq-archive header-only reads and v3 decoding](/quest/0.22.x-later/moq-archive-meta-reads.md) - ships `2..=3` skip decoding before writers emit v3
