# [M] Prove moq-mux MPEG-TS follower, release, and programs adapters with klaw

## Goal

Exhaustively check `moq-mux`'s retained MoQ-side MPEG-TS adapters (`rs/moq-mux/src/container/ts/{follower,release,programs}.rs`) with `klaw::history` (for unmodified real-adapter replay) and `klaw::live` (for the follower/release handover drain skeleton) in `cargo nextest`, proving seamless publisher identity stitching and return, clock-break/stall shedding consistency, and lossless multi-program PAT/PMT lifecycle and shared-PID tally handoff.

Non-goals: pure MPEG-TS packet framing, PSI parsing, PCR/PTS math, or T-STD scheduling (moved to `kodecs-mpegts` and verified in [moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220)); standalone `.tla` specs.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan`):
- ✅ Gate `moq-mux` MPEG-TS adapter proofs on both [kodecs-mpegts](/quest/0.22.x/kodecs-mpegts.md) (so proofs target only the retained MoQ shells after engine extraction) and `klaw::history` (so `Follower`, `Release`, and `Programs` replay unmodified without duplicating their MoQ state, paired with a small liveness-only `klaw::live` skeleton solely for handover drain termination since `klaw::history` checks bounded safety only) (rejected: running before `kodecs-mpegts` lands; extracting full mirror structs on `klaw 0.6.0`).

Scope:

1. **Identity handoff and release stitching (`ts/follower.rs`, `ts/release.rs`)**:
   - Check a small liveness-only `klaw::live` handover skeleton (`Serving::{Ours, Gone, ...}`, `pending` identity acquisition, `follow_timer`, draining buffered output before switching clocks, returning identity resume) proving handoff and departure always drain and settle cleanly without stranding buffered output or wedging on a disappearing pending identity.
   - Replay unmodified `Follower` + `Release` with `klaw::history` over bounded identity arrival/departure/return, `follow_timer` expiry, clock-break, and late-object/stall-shedding sequences, verifying `discontinuity` counts, clean `departed` error ordering after drain, and no dropped seam packets on warm stitch. (Keep randomized jitter/clock-drift property coverage in [ts-verify/proptest](/quest/0.22.x/ts-verify/proptest.md), while this quest owns exhaustive state-machine sequences.)
2. **Multi-program multiplex adapter (`ts/programs.rs`)**:
   - Replay unmodified `Programs` with `klaw::history` over bounded PAT revisions (adding, moving PMT PIDs, retiring, and re-adding programs), late-PMT `PMT_LIMIT` deadlines, and shared elementary/PMT PIDs.
   - Prove `NoOrphanedBroadcasts` (every retired program finishes its tracks and unannounces; a returning program gets a fresh identity), `UnclaimedGatingSound` (unclaimed PIDs count only once every listed program has its PMT or is late), and `SharedPidTallyConserved` (retiring the program timing a shared PID hands ownership using the existing successor rule, including carrier preference for programs carrying the elementary stream over earlier read-only readers, without losing or double-counting tallies).
3. Include `find` witnesses for warm stitch, identity return, late-PMT timeout, and shared-PID handover. Fix small non-breaking root causes inline; file reproducible fix quests for larger ones.

Public API: none. Wire: none.

## Required

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - extracts the pure MPEG-TS engine first so these proofs cover only the retained MoQ adapters
- [Check moq-net bounded histories once per candidate with klaw::History](/quest/0.22.x/net-klaw-history-models.md) - bumps workspace `klaw` to a `klaw` release shipping `History` and validates the pattern in `moq-net`

## Related

- [Harden MPEG-TS software verification](/quest/0.22.x/ts-verify/README.md) - complementary fuzzing and real SRT/GStreamer interop
- [Add proptest state-machine verification for jitter](/quest/0.22.x/ts-verify/proptest.md) - owns randomized `jitter.rs` arrival-timing and clock-drift property tests; this quest owns exhaustive `Follower`/`Release`/`Programs` state-machine histories
