# [XS] @moq/publish's libopus ports have every upstream fix they need

## Goal

@moq/publish's voice gate ports of libopus (`js/publish/src/audio/analysis.ts`,
`mlp.ts` and `vad.ts`) carry every fix libopus has landed in the code they
port since the last check, each ported with its test or recorded as not
applying, and each file's header names the libopus revision checked.

## Plan

Recurring child of the [vendor sync](/quest/0.24/vendor-sync/README.md), which
says how each run works and recurs. New in the 2026-12-16 scan: the ports
landed 2026-11-17 in [moq-dev/moq#8998](https://github.com/moq-dev/moq/pull/8998)
and [moq-dev/moq#9031](https://github.com/moq-dev/moq/pull/9031).

Start at libopus 1.6.1, which each file's header names. Diff
[xiph/opus](https://gitlab.xiph.org/xiph/opus) from the `v1.6.1` tag to the
default branch, plus its security advisories, for the files the headers list:
`src/analysis.c`, `src/mlp.c` and `src/mlp_data.c` (the tonality analysis, as
far as its activity probability needs), the DTX activity decision in
`src/opus_encoder.c`, and `silk/VAD.c` with `silk/ana_filt_bank_1.c`,
`silk/sigm_Q15.c` and `silk/lin2log.c`. A fix elsewhere in the encoder does
not apply. moq-dev/kodecs's `quest/m2/upstream-sync.md` checks the same
upstream for kodecs-opus; use its findings as a reference only, since they do
not show a fix reached these TypeScript ports.

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run once per release cycle
