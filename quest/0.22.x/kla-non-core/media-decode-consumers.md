# [M] Prove moq-audio and moq-video decode consumer lifecycles with kla::history

## Goal

Exhaustively check the unmodified `moq-audio` and `moq-video` decode consumers (`rs/moq-audio/src/decode/consumer.rs`, `rs/moq-video/src/decode/consumer.rs`, and `rs/moq-video/src/decode/backend/reorder.rs`) with `kla::history` in `cargo nextest` over deterministic stub decoder backends, proving ordered drain before `Read::Gap` and `Read::End`, clean restart after terminal `End` or flush, bounded audio PLC that never crosses `Read::End`, and presentation-ordered video B-frame reordering.

Non-goals: real hardware/software codec execution (GPU/MediaCodec/VideoToolbox/Opus DSP), audio resampling or jitter-buffer math (covered by property/differential tests), or standalone `.tla` specs.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan`):
- ✅ Gate `moq-audio` and `moq-video` decode consumer verification on `kla::history` ([moq-dev/moq#11390](https://github.com/moq-dev/moq/issues/11390)) so the real non-`Clone` consumers (4.9k and 2k LOC) are checked directly against deterministic stub backends without manual state-machine extraction (rejected: extracting mirror structs on `kla 0.4.0`).

Scope:

1. **Deterministic stub decoder backends**:
   - Provide test-only deterministic stub backends for `moq-audio` (modeling codec delay, optional PLC concealment, drain/tail trim, flush, and reopen) and `moq-video` (modeling decode-order vs presentation-order delay, flush, drain, and sequence-change/reopen).
2. **`moq-audio` decode consumer (`rs/moq-audio/src/decode/consumer.rs`)**:
   - Replay bounded histories of `Start::{Oldest, Latest}`, encoded frames, missing-group and timestamp gaps, terminal `Read::End`, post-`End` fresh-encoder restarts, and flush/reopen events with `kla::history`.
   - Prove `DrainBeforeEndAndGap`, `PlcBoundedAndNeverCrossesEnd` (concealed media stays within `CONCEAL_MAX` and never bridges a declared `Read::End`), `RestartAfterEndClean` (reopening after terminal `End` emits the new encoder's first frame without wedging or mixing prior codec/resampler tail), and `StartLatestSkipsBacklog`.
3. **`moq-video` decode consumer and `Reorder` (`rs/moq-video/src/decode/{consumer.rs,backend/reorder.rs}`)**:
   - Replay bounded histories of `Start::{Oldest, Latest}`, B-frame decode-order frames, `set_depth` sequence changes, gaps, `Read::End`, flush, and resume with `kla::history` (plus direct `Machine` check on `Reorder` if smaller).
   - Prove `DrainBeforeGapAndEnd`, `ResumeAfterFlushDelivers` (flushing never strands or drops the next keyframe/picture), and `ReorderPresentationOrder` (pictures within `depth` leave in nondecreasing timestamp order and every held picture leaves on `drain()`).
4. Include `find` witnesses for terminal-`End` restart, flush resume, and PLC-vs-`End` boundary cases. Fix small non-breaking root causes inline; file reproducible fix quests for larger ones.

Public API: none. Wire: none.

## Waiting

- kixel-ai/kla: publish a `kla` release with the serial `History` API and adopt it in `moq`'s workspace `Cargo.toml` ([moq-dev/moq#11390](https://github.com/moq-dev/moq/issues/11390)); verify with `cargo info kla` and that root `Cargo.toml` pins a release exposing `kla::history`
