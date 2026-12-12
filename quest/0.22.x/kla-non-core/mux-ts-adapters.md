# [M] Prove moq-mux MPEG-TS follower, release, and programs adapters with kla

## Goal

Exhaustively check `moq-mux`'s retained MoQ-side MPEG-TS adapters (`rs/moq-mux/src/container/ts/{follower,release,programs}.rs`) with `kla::history` (for unmodified real-adapter replay) and `kla::live` (for the follower/release handover drain skeleton) in `cargo nextest`, proving seamless publisher identity stitching and return, clock-break/stall shedding consistency, and lossless multi-program PAT/PMT lifecycle and shared-PID tally handoff.

Non-goals: pure MPEG-TS packet framing, PSI parsing, PCR/PTS math, or T-STD scheduling (moved to `kodecs-mpegts` and verified in [moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220)); standalone `.tla` specs.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan`):
- ✅ Gate `moq-mux` MPEG-TS adapter proofs on both [kodecs-mpegts](/quest/0.22.x/kodecs-mpegts.md) (so proofs target only the retained MoQ shells after engine extraction) and `kla::history` ([moq-dev/moq#11390](https://github.com/moq-dev/moq/issues/11390)) so `Follower`, `Release`, and `Programs` replay unmodified without duplicating their MoQ state (rejected: running before `kodecs-mpegts` lands; extracting mirror structs on `kla 0.4.0`).

Scope:

1. **Identity handoff and release stitching (`ts/follower.rs`, `ts/release.rs`)**:
   - Extract the pure handoff skeleton (`Serving::{Ours, Gone, ...}`, `pending` identity acquisition, `follow_timer`, draining buffered output before switching clocks, returning identity resume) and prove with `kla::live` that handoff and departure always drain and settle cleanly without stranding buffered output or wedging on a disappearing pending identity.
   - Replay unmodified `Follower` + `Release` with `kla::history` over bounded identity arrival/departure/return, `follow_timer` expiry, clock-break, and late-object/stall-shedding sequences, verifying `discontinuity` counts, clean `departed` error ordering after drain, and no dropped seam packets on warm stitch.
2. **Multi-program multiplex adapter (`ts/programs.rs`)**:
   - Replay unmodified `Programs` with `kla::history` over bounded PAT revisions (adding, moving PMT PIDs, retiring, and re-adding programs), late-PMT `PMT_LIMIT` deadlines, and shared elementary/PMT PIDs.
   - Prove `NoOrphanedBroadcasts` (every retired program finishes its tracks and unannounces; a returning program gets a fresh identity), `UnclaimedGatingSound` (unclaimed PIDs count only once every listed program has its PMT or is late), and `SharedPidTallyConserved` (retiring the program timing a shared PID hands ownership to the earliest remaining reader without losing or double-counting tallies).
3. Include `find` witnesses for warm stitch, identity return, late-PMT timeout, and shared-PID handover. Fix small non-breaking root causes inline; file reproducible fix quests for larger ones.

Public API: none. Wire: none.

## Waiting

- kixel-ai/kla: publish a `kla` release with the serial `History` API and adopt it in `moq`'s workspace `Cargo.toml` ([moq-dev/moq#11390](https://github.com/moq-dev/moq/issues/11390)); verify with `cargo info kla` and that root `Cargo.toml` pins a release exposing `kla::history`

## Required

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - extracts the pure MPEG-TS engine first so these proofs cover only the retained MoQ adapters

## Related

- [Harden MPEG-TS software verification](/quest/m3/ts-verify/README.md) - complementary fuzzing, jitter proptests, and real SRT/GStreamer interop
