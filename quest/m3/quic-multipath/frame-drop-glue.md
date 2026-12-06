# [S] kuic's receive path inlines the frame drop again

## Goal

`process_payload` stops calling `Frame`'s out-of-line drop glue for each
received frame, winning back most of the cost the frame codecs left on the
receive path: about 26 of the 32 instructions a frame they added, which
came to +0.6% to +0.8% on `receive_reset` and `receive_stop`
([moq-dev/moq#10451](https://github.com/moq-dev/moq/pull/10451); the
maintainer accepted it there on 2026-12-03 and moved the fix to per-path
state). The wire and the public API are unchanged.

## Plan

Split out of per-path state on 2026-12-06 (maintainer, on
[moq-dev/moq#10787](https://github.com/moq-dev/moq/pull/10787), from an
outside analysis of that quest): ✅ it lands on its own, ahead of the path refactor,
so its win can't hide a regression there (rejected: bundling it with
[the path route](/quest/m3/quic-multipath/path-route.md)). It shares no code
with the refactor beyond about five lines of `connection/mod.rs`, so it can
start at once.

Once `Frame` gained `PathAck`, whose `Bytes` needs dropping, LLVM stopped
inlining `Frame`'s drop glue into `process_payload`, so every received frame
that moves nothing out (RESET_STREAM, MAX_DATA, PING, ...) now calls it.
Routes:

- An out-of-line, cold drop for the frames that own bytes, so the arms that
  move nothing out drop inline. This keeps `Frame`'s shape. `Frame` itself
  can't implement `Drop`, since `process_payload` moves fields out of it, so
  the cold path wraps the byte-owning fields (with `ManuallyDrop` where a
  wrapper's `Drop` would still inline `Bytes::drop`), without slowing the
  hot drops of `Stream::data` after it is moved out.
  [moq-dev/moq#10451](https://github.com/moq-dev/moq/pull/10451) traced 26 of the
  32 instructions to the drop glue and 6 to `Iter::next` rewrapping a
  `Result` as an `Option`, so expect to win back about 26.
- `Ack` carries an optional path and PATH_ACK shares the ACK variant, with
  `Ack::timestamps` boxed (allocating only when receive timestamps are
  negotiated) to make room, as the frames piece's outside review proposed.
  Boxing alone keeps both byte-owning arms and adds a dealloc, so it is no
  route by itself. This reverses the separate `Frame::PathAck` variant the
  frames piece landed, so ask the maintainer before taking it.

Confirm with callgrind that `process_payload` no longer calls
`drop_glue::<Frame>`, and update `size_of::<Frame>()`'s assertion in
`frame.rs` if `Frame` shrinks. `multipath_coding`,
`receive_timestamps_coding`, and the `fuzz::frame` differential test cover
the codecs.

Measure per [the epic](/quest/m3/quic-multipath/README.md): no counted row
more than 1% over the merge-base, the receive rows down by about 26
instructions a frame, and hardware counters read against A/A copies.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`
