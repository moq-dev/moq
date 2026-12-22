# [M] Fail moq play to files when a track is cut short

## Goal

`moq play` to files keeps what it wrote and exits with an error when a track
fails before its end. The cut tail in
`integration::files::files_play_back_through_a_relay` is traced to its cause and
fixed there. `integration::adapt::a_listening_publisher_adapts_to_its_subscriber`
waits for the encoder to recover instead of sampling a fixed window.

Non-goals: raising `--linger` or a timeout to hide the cut tail.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ exit nonzero (rejected:
exit 0 with the truncation in `--metrics`).

Each test failed once beside other tests and passed alone. The relay test lost
26 of 60 pictures while the player exited successfully.

**Hidden failure.** `rs/moq-watch/src/media.rs:119-126` sends `Event::Offline`
when an identity's playback ends and only logs the error if it failed. Once the
catalog has finished, `rs/moq-cli/src/play/file.rs` takes `Offline` as a clean
end and returns `Ok`, at line 265 and again at line 272 for the other order.

1. Start with a deterministic test where a track fails after the catalog
   finishes, then one where it fails just before. Both must fail today.
2. Expose why playback ended from `moq-watch` without changing what
   `Status::Offline` means: a player still waits for the next identity after a
   failure, and playing one clears it. A publisher that drops before finishing
   its catalog may still come back, so that stays a wait. `moq play` checks the
   failure at both exits, and where playback ends for good: `over()` on `Ended`,
   as when the origin closes, and the picture queue ending. Test an origin that
   closes after the failure.
3. Count a half left with nothing playing because its renditions failed before
   their first frame. `open_first` (`rs/moq-watch/src/media.rs:955`) only lists
   those as rejected, which is dropped while the other half plays. Falling back
   to another rendition is no failure, nor is a codec this build can't decode.
   Test a half that fails this way while the other plays, and a fallback.
4. Report the failure only after the queues drain. `file.rs:199` skips
   `drain()` when `run` returns an error, so returning one from those exits
   would drop decoded pictures that are written today. Assert that the last
   decoded picture and the manifest are on disk.

**Cut tail.** With the error visible, find which hop ended the track early. One
lead is the publisher's `--linger 2s` (`rs/moq-cli/src/integration/files.rs:241`)
expiring while a slowed player still has media to read. Slow only the player,
such as with an injected delay, never the host. Fix what the trace shows.

**Adapt test.** `rs/moq-cli/src/integration/adapt.rs:262` compares mean frame
sizes in a fixed window after the link widens. Read until the frames recover,
bounded by the existing `TIMEOUT`, and do the same for the drop if it has the
same weakness. An encoder that never adapts must still fail.

Public API: at most an additive accessor on `moq_watch`. CLI: a truncated
`moq play` to files now exits nonzero. Wire: none.

## Closes

- [#12891](https://github.com/moq-dev/moq/issues/12891)
