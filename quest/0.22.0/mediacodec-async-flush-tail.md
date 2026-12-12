# [S] The async decoder hands a MediaCodec flush tail out picture by picture

## Goal

`decode::Sink` and `decode::Consumer` drain a MediaCodec decoder's flush tail
longer than the codec's output budget, as the synchronous `Decoder` does, so
an Android track that ends or a transcode group boundary doesn't fail the
decoder with `CodecGone`.

## Plan

Found by [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868). That PR
makes the MediaCodec backend's `flush` only signal end of stream and `receive`
hand the tail out one picture at a time, since a Pixel 10 Pro's
`c2.google.avc.decoder` counts every image a consumer holds against an output
budget of 4. A synchronous caller that drops each picture as it receives it
gets the whole tail.

The decode thread behind `Sink` (`rs/moq-video/src/decode/sink.rs`, `collect`)
still receives every picture into its queue before `Sink::flush` returns, so
the queue holds the whole tail at once. Past the budget, the codec can't
render the next picture, and the drain fails after its timeout. `Consumer`
reads through the same sink.

Test: on a device, decode a backlog of more than 4 pictures through a `Sink`
without receiving, flush, and read the tail one picture at a time, as
`flushes_a_backlog_one_picture_at_a_time` does for the backend.

## Waiting

- Maintainer: How should the async decoder hand out a flush tail longer than a hardware decoder's output budget?
  - Async receive (Recommended) - add an async per-picture read to `Sink` that asks the decode thread for one picture at a time, deprecating the synchronous `receive` while `phase = "additive"`; the codec renders each picture into the slot the last one freed
  - Pause the worker's drain - keep the API; the decode thread stops receiving while its queue holds a few frames and resumes as the caller pops, which needs a pop wakeup and a constant guessing the device's budget

## Related

- [MediaCodec resume after flush](/quest/0.22.0/mediacodec-resume-after-flush.md) - the same flush path, on the encoder
