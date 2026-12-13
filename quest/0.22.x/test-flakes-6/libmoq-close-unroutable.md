# [XS] Fix the closing_a_broadcast_ends_its_open_tracks_as_unroutable flake

## Goal

`libmoq`'s `test::closing_a_broadcast_ends_its_open_tracks_as_unroutable`
(`rs/libmoq/src/test.rs`) passes deterministically. It failed once after
0.012 s under a full `just check` on the
[moq-dev/moq#11531](https://github.com/moq-dev/moq/pull/11531) branch, whose
only `moq-net` change was a comment, and passed alone and across the whole
`libmoq` suite right after.

## Plan

- The run's output was lost, so first reproduce it without loading the host:
  pin the test to one core with `taskset` or inject delays around
  `moq_publish_close` and the track reader's callback.
- Suspects: the reader's callback fires before the close, so the first
  `(code, retry)` on the channel is not the close's verdict; or the retry
  verdict read inside the callback races another error recorded on the
  thread.
- Fix the root cause without retries or looser assertions.
