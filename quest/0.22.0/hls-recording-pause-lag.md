# [S] Let moq-hls recording cursors survive pauses longer than the live window

## Goal

A caught-up `moq-hls` recording `segments::Consumer` survives a live broadcast pause longer than `window` or `MAX_SEGMENTS` without returning `Error::RecordingLagged` and without losing an unread pre-pause media segment (whose groups the source still serves) that closes when the broadcast resumes, while preserving audio/video multi-rendition discontinuity alignment and continuing to return `RecordingLagged` when a genuinely slow consumer falls behind unread media segments.

Non-goals: unbounded retention for slow consumers, retaining media past a publisher's declared `max_age` (which still fails loudly with `SegmentUnavailable`), adding HLS text renditions in `0.22` (deferred to [text-export](/quest/0.23/text-export.md)), changing HTTP live playlist window bounds (`window` / `MAX_SEGMENTS = 256`), or changing `moq-hls`'s public `Segment` / `Info` / `Error` types.

## Plan

Verified root cause in `rs/moq-hls/src/export/grid.rs:448-486` and `rs/moq-hls/src/export/segments.rs:224-234, 278-311`:
- When a publisher pauses mid-segment for longer than `window` (or `MAX_SEGMENTS = 256` slots) and then resumes, `Grid::place` emits the closing pre-pause `Slot::Media` followed immediately by up to `max_gaps` `Slot::Gap` (`Row { stop: true }`) rows in the same burst.
- `segments::Producer::push` evicts from the front of `state.rows` whenever `evicts(window, len, rest)` holds, dropping both the just-emitted unread pre-pause media row and older gap rows before a caught-up recording `Consumer` wakes up.
- `State::next_at` then observes `position.1 < first` (`self.produced - self.rows.len()`) and returns `Err(Error::RecordingLagged)` even though the consumer never lagged on media.

Implementation steps:
- Separate unread media retention / gap eviction accounting for recording cursors from the bounded HTTP live playlist window (`state.rows`):
  - Track the newest evicted *media* (`!row.stop`) append position separately from gap-only evictions, and retain unread media rows across a gap burst (bounded by the media window / `MAX_SEGMENTS` media rows so a genuinely slow consumer still fails with `RecordingLagged`, never holding unbounded memory).
  - When a caught-up cursor wakes up after only gap rows (`stop: true`) were evicted ahead of its position, deliver any retained unread pre-pause media row first (while the source still serves its groups) and then advance the cursor past the evicted gap-only span onto the oldest remaining row in the window (matching `segments::Consumer::poll_next`'s documented gap-skip contract, keeping absolute `Segment::discontinuity` and `Segment::segment` numbers aligned across audio and video renditions).
  - Keep `RecordingLagged` strictly for resets and evicted unread media rows (slow consumers).
- Add unit tests in `rs/moq-hls/src/export/segments.rs` and integration tests in `rs/moq-hls/src/export/mod.rs` covering:
  1. a pause longer than `window` and longer than `MAX_SEGMENTS` slots where the cursor is parked on a clean boundary;
  2. a mid-segment pause longer than `window` / `MAX_SEGMENTS` where the final pre-pause segment closes in the same burst as the idle gap rows (verifying the pre-pause media segment is delivered intact before resuming post-pause);
  3. multi-rendition (audio + video) discontinuity alignment across a long pause;
  4. a genuinely slow consumer falling behind real media segments still returning `Error::RecordingLagged`.

Public API: none (behavior fix under `segments::Consumer`'s existing `Segment` and `Error::RecordingLagged` contract). Wire: none.

## Closes

- [#11263](https://github.com/moq-dev/moq/issues/11263)

## Related

- [Text export](/quest/0.23/text-export.md) - HLS text rendition export deferred to `0.23`
