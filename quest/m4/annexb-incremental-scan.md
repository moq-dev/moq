# [S] Scan streamed Annex B H.264 and H.265 NAL units incrementally

## Goal

`h264::Split::decode` (`rs/moq-mux/src/codec/h264/split.rs`) and `h265::Split::decode` (`rs/moq-mux/src/codec/h265/split.rs`) persist their Annex B scan cursor across chunks so incomplete NAL units arriving in small reads scan in O(N) total bytes instead of rescanning `self.tail` from byte 0 on every chunk (O(N^2)).

Non-goals: changing public `moq-mux` APIs or H.264/H.265 output framing.

## Plan

Tracked in [moq-dev/moq#10217](https://github.com/moq-dev/moq/issues/10217).

Today both splitters construct a fresh `NalIterator::new(&mut self.tail)` (`rs/moq-mux/src/codec/annexb.rs`, `start: None`) on every `decode` call.

Steps:
- Persist the scan offset (backing up at most 3 bytes across chunk boundaries so split 3-byte/4-byte start codes `00 00 01` / `00 00 00 01` are never missed) in `h264::Split` and `h265::Split` / `annexb.rs`.
- Add unit tests covering 1-byte and split-start-code chunking parity with whole-buffer decoding, plus a before/after benchmark on a large keyframe fed in small reads.

Public API: none. Wire: none.

## Closes

- [#10217](https://github.com/moq-dev/moq/issues/10217)
