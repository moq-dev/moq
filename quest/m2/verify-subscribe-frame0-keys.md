# [S] The subscribe model covers groups keyed by frame 0

## Goal

`/verify-subscribe` passes against `main` after
[moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848), and its model reflects any
change #9848 made to the functions it covers, so lite-07 freezes on a checked design.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop). It sits in
m2 because it checks lite-07 wire behavior before
[lite-07 finalization](/quest/m2/lite07-finalize.md) freezes it.

#9848 rekeyed groups by frame 0 and changed functions `rs/moq-net/verify/subscribe/` models
(subscription group accounting, drops and relay demand folding). It landed without a model
run (~11 min). Run the skill; if the model no longer matches the code, update it, and fix any
counterexample at its cause in the code.

## Related

- [lite-07 finalization](/quest/m2/lite07-finalize.md) - freezes the wire this checks
