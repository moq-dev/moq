# [S] Fix semantic MPEG-TS export false decode-deadline failure on VBR group-per-frame streams

## Goal

Semantic MPEG-TS export (`moq export ts` with no `--mux-rate` and default delay) exports steady VBR all-intra (group-per-frame) streams without falsely locking onto an inflated mux rate or failing a decode deadline ~24 s in, pinned by a deterministic regression test.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12391](https://github.com/moq-dev/moq/issues/12391) (found while adding the semantic `test/steady` soak in [moq-dev/moq#12370](https://github.com/moq-dev/moq/pull/12370)).

Repro on `main`: a steady 60 fps VBR stream (`testsrc2` 160x120, `-crf 30`, no `-muxrate`, `keyint=1:min-keyint=1:scenecut=0 -bf 0`, ~950 kb/s video, exact 1500-tick DTS step throughout, with or without AAC) fails deterministically ~24 s into `just test ts --source ../vbr.ts --duration 40` with `MPEG-TS output missed a decode deadline on PID 256 at 1150560 b/s (estimated needed rate 41698400 b/s); raise the delay to 2.6s...`. Both CBR (`-muxrate 2000000`) with `keyint=1` and VBR with `keyint=60` pass 40 s, isolating the trigger to measured (undeclared) mux-rate estimation combined with a group per frame.

Guidance:

- Reproduce locally with the synthetic 60 fps all-intra VBR TS clip and inspect `moq-mux`'s TS export rate measurement / T-STD scheduling on group-per-frame input to find why the estimated rate jumps to ~42 Mbit/s at ~24 s.
- Fix the root cause in `rs/moq-mux` without weakening T-STD decode-deadline enforcement or raising default delay.
- Pin the root cause with a fast deterministic unit test in `rs/moq-mux` reproducing the measured-rate + group-per-frame VBR cadence.

Public API: none. Wire: none.

## Closes

- [#12391](https://github.com/moq-dev/moq/issues/12391)
