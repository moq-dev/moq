# [S] Answer past moq-transcribe gap runs through Deepgram's pre-recorded endpoint

## Goal

`moq-transcribe` measures Deepgram's pre-recorded endpoint for past-span gap runs against real-time streaming (currently ~6.8 s for 6 s of audio) and switches past gap runs to it if utterances map onto groups identically and answer faster.

Non-goals: changing live streaming transcription or adding Deepgram Audio Intelligence features (summarization, topics, sentiment, intents).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10889](https://github.com/moq-dev/moq/issues/10889) (follow-up to [moq-dev/moq#10858](https://github.com/moq-dev/moq/pull/10858), allowed by `quest/m3/transcribe/crate.md:60-62`).

Steps:
- Measure answer latency on the same 6-second unheard span (`examples/latency.rs`) via Deepgram's pre-recorded endpoint (`utterances=true`, word timing, `mip_opt_out=true`).
- If it answers meaningfully faster and utterances map onto groups cleanly (one group of final segments per utterance, respecting the same lead-in, floor, and ceiling bounds and never mutating kept groups), implement it for past gap runs while keeping `/v1/listen` streaming for live sessions. If measurements don't justify the second path, record the numbers and close.

Public API: none. Wire: none.

## Required

- [moq-transcribe with a Deepgram backend](/quest/m3/transcribe/crate.md) - lands `moq-transcribe` ([moq-dev/moq#10858](https://github.com/moq-dev/moq/pull/10858))

## Closes

- [#10889](https://github.com/moq-dev/moq/issues/10889)
