# [S] The MediaCodec decoder flushes a tail longer than the codec's output budget

## Goal

`Decoder::flush` on the MediaCodec backend returns every picture the codec still
holds, however many there are, on hardware decoders that cap how many output
images a consumer may hold. Today the flush fails once the tail outgrows that
cap, and the decoder takes no more input.

## Plan

Found by [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868)'s device
run on a Pixel 10 Pro (Android 17, `c2.google.avc.decoder`).
`reencodes_a_hardware_buffer_without_reading_it_back` failed 7 of 31 runs with
`MediaCodec did not reach end of stream within 1s` from a decoder's `flush_all`.

Cause: `drain_tail` (`rs/moq-video/src/decode/backend/mediacodec.rs`) signals end
of stream, then acquires every tail picture into `ready` and hands none out
until the end-of-stream buffer arrives. This Codec2 decoder counts an image the
consumer holds against its output budget, which was 4 here, not the reader's
`QUEUE_DEPTH` of 8. With 4 tail images held it can't render the rest or emit
end of stream. Every failing run had `ready == 4` at the timeout. Every passing
run had a tail of 3 or fewer. The tail grows when `decode` (which never waits
for output) outpaces the codec, as during the encoder's first-draw EGL setup.

Recommended fix, inside the existing contract (`Decoder::flush` already says
`receive` returns the held frames afterwards): `flush` only signals end of
stream and marks the stream draining, and `receive` drains with
`DRAIN_TIMEOUT` whenever `ready` is empty while draining. It runs the codec
flush once end of stream arrives. A consumer that drops each frame as it
receives it then frees the slot the next picture needs. Test: decode a
backlog of more than 4 pictures without receiving, flush, and receive them one
at a time on a device. Then rerun the re-encode test in a loop.

## Waiting

- Maintainer: How should the MediaCodec decoder hand out a flush tail longer than the codec's output budget?
  - Drain in receive (Recommended) - `flush` signals end of stream and `receive` drains incrementally, so each dropped frame frees the next slot; no public API change
  - Bound the backlog in decode - `decode` waits for output once a few pictures are in flight, keeping the tail short; adds a per-frame wait and still guesses the device's budget

## Related

- [MediaCodec resume after flush](/quest/0.22.0/mediacodec-resume-after-flush.md) - the same flush path, and its decoder check
