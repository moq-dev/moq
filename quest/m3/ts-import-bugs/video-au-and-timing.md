# [M] Fix TS import video AU assembly, parameter-set bootstrap, and VUI timing

## Goal

The semantic TS importer's video access-unit assembler and VUI timing helper (`video.rs`, `video_timing.rs`, `codec/h264/split.rs`, `codec/h265/split.rs`) handle multilayer HEVC, cached parameter-set bootstrap, EOS/EOB resets, H.264 Data Partitions, and malformed VUI fractions without mis-splitting frames or silently truncating negative timestamps to `0`.

## Plan

Defects to fix (each with a regression test):
1. **Multilayer HEVC classification**: align `rs/moq-mux/src/container/ts/video.rs` HEVC layer/NAL classification with `rs/moq-mux/src/codec/h265/split.rs` (`nuh_layer_id == 0` base-layer check).
2. **Parameter-set bootstrap & EOS/EOB state**: stop gating cached parameter-set bootstrap on `unit.parameters == true`, and clear `self.parameters = false` on EOS/EOB (`video.rs`).
3. **H.264 Data Partition B/C splitting**: stop treating H.264 Data Partition B/C NAL units as new primary-picture slice boundaries in `video.rs` and `rs/moq-mux/src/codec/h264/split.rs`.
4. **VUI timing guards**: guard `vui.time_scale > 0 && vui.num_units_in_tick > 0` in `rs/moq-mux/src/container/ts/video_timing.rs` and reject negative derived timestamps instead of truncating `(-denominator..0)` to `0`.

Public API: none. Wire: none.
