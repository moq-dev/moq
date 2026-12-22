# [S] Stream MKV export blocks in unknown-size clusters

## Goal

`mkv::Export` writes `SimpleBlock`s as they arrive inside EBML unknown-size
`Cluster` elements instead of buffering each cluster until rollover, so
audio-only exports emit blocks immediately rather than stalling for ~33 s and
video exports no longer hold an entire GOP before emitting bytes.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of
[moq-dev/moq#12944](https://github.com/moq-dev/moq/issues/12944)): ✅ split
`#12944` into MKV streaming clusters here and TS variable-rate `muxRate: 0` in
[Record variable-rate MPEG-TS muxRate as 0 and avoid initial join loss](/quest/0.22.0/ts-export-vbr-mux-rate.md),
writing MKV blocks immediately in unknown-size clusters (rejected: keeping
buffered clusters with a shorter audio-only duration cap).

- In `rs/moq-mux/src/container/mkv/export.rs:1006-1034`, `feed_frame` currently
  appends frames into a buffered `ClusterBuilder` and emits bytes only on
  cluster rollover (video keyframe once the cluster has video, `i16` relative
  timestamp overflow at ~32.7 s, or explicit `with_fragment_duration`). On an
  audio-only export without `--fragment-duration`, nothing rolls until `i16`
  overflow (~33 s), and with 2 s GOP video the first cluster waits for a full
  GOP plus jitter delay.
- Replace buffered cluster accumulation with unknown-size `Cluster` headers
  (the same EBML unknown-size VINT encoding already used for `Segment`) plus
  `Cluster.Timestamp`, streaming each `SimpleBlock` out as soon as `feed_frame`
  receives it.
- Keep cluster boundaries on video keyframes (once the cluster already carries
  video), `i16` relative timestamp overflow, and explicit
  `with_fragment_duration` caps by emitting a new unknown-size `Cluster` header
  and `Timestamp` ahead of the block that starts the new cluster. Keep
  `with_fragment_duration(Duration::ZERO)` emitting one cluster per frame.
- Wait for [moq-dev/moq#12894](https://github.com/moq-dev/moq/pull/12894)
  (which refactors `ClusterBuilder` and `SimpleBlock` in `mkv/export.rs`) to
  land first, and preserve its single-copy block encoding when switching to
  streaming output.
- Verify with unit/integration tests that audio-only export emits its first
  audio block immediately, video emits blocks mid-GOP, `i16` overflow and
  `with_fragment_duration` open fresh clusters cleanly, and both `mkv::Import`
  and `ffmpeg` parse the resulting stream.

Public API: none. Wire: none (standard EBML unknown-size Matroska clusters).

## Waiting

- moq-dev/moq: [moq-dev/moq#12894](https://github.com/moq-dev/moq/pull/12894) merges or closes (overlaps `ClusterBuilder` and `SimpleBlock` in `rs/moq-mux/src/container/mkv/export.rs`). Check: PR #12894 is merged or closed.

## Related

- [Record variable-rate MPEG-TS muxRate as 0 and avoid initial join loss](/quest/0.22.0/ts-export-vbr-mux-rate.md) - sibling quest for `#12944` that owns closing the issue
- [moq-dev/moq#12944](https://github.com/moq-dev/moq/issues/12944) - source issue (closed by `ts-export-vbr-mux-rate`)
