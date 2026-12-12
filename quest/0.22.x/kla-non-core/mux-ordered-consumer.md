# [M] Prove moq-mux ordered container consumer invariants with kla::history

## Goal

Exhaustively check the unmodified `moq-mux` ordered container consumer (`rs/moq-mux/src/container/consumer.rs`) over real `moq_net` tracks with `kla::history` in `cargo nextest`, proving ascending group traversal and preservation of frame decode order, `Delay::{min, max}` and warmup age-skipping, `Read::Gap` reporting on cuts and skips, and clean draining before `Read::End` across all bounded event sequences.

Non-goals: rewriting `Consumer` into a `Clone + Eq + Hash` mirror struct, proving container byte parsers (covered by fuzzing/Kani), or standalone `.tla` specs.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan`):
- ✅ Gate `moq-mux` ordered consumer verification on `kla::history` shipping and being adopted in `moq` ([moq-dev/moq#11390](https://github.com/moq-dev/moq/issues/11390)) so the real 6.7k-LOC `Consumer` is replayed unmodified once per candidate prefix with zero spec-vs-code drift (rejected: extracting a separate `Clone + Eq + Hash` mirror on `kla 0.4.0`).

Scope:

1. Build a deterministic `kla::History` harness driving the real `moq_mux::container::Consumer` over an in-process `moq_net` track and a tiny synthetic `Container` implementation.
2. Offer bounded histories of:
   - Out-of-order group openings, frame writes, `FrameEnd` markers (opening vs trailing), `GroupEnd`, mid-group `Cut`s, publisher `skip_groups`, and track finish/abort.
   - Consumer reads interleaved with `Delay::{min, max}` / `Playout::warmup` configurations and simulated clock steps.
3. Prove invariants over each replayed observation:
   - `NoSilentLoss`: after delivery has started, every lost, expired, or cut media group before a resumed group yields `Read::Gap` (excluding publisher-declared key skips, which hold no group, and pre-start backlog skips).
   - `OrderedGroupAndDecodeOrder`: groups traverse in ascending start order, frames never duplicate across groups, and frames within each group preserve decode order (B-frame presentation timestamps may decrease; presentation reordering belongs to `moq-video`'s decoder).
   - `EndDrainsPrecedingMedia`: every buffered frame before a declared `Read::End` or `Read::Gap` is emitted ahead of it.
   - `NoStallBehindExpiredGroup`: once newer media exceeds `Delay::max`, a stalled open group is skipped rather than wedging reads.
4. Use `find` to prove witness reachability for out-of-order delivery, mid-group cut recovery, warmup backlog skip, and `Read::End` transitions. Fix small non-breaking root causes inline; file reproducible fix quests for larger ones.

Public API: none. Wire: none.

## Waiting

- kixel-ai/kla: publish a `kla` release with the serial `History` API; verify with `cargo info kla` (whichever quest runs first bumps `kla` in workspace `Cargo.toml`, coordinating with [moq-dev/moq#11390](https://github.com/moq-dev/moq/issues/11390))
