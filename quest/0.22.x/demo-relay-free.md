# [M] Add an optional world model to the relay-free demo

## Goal

Drive a real-time world model from the viewer's controls using the same
`Renderer` interface as the CPU grid in [PR #10797](https://github.com/moq-dev/moq/pull/10797).
Keep the grid as the default so the [demo](/demo/relay-free/README.md) and
browser smoke run without weights or a GPU.

## Plan

- Decide whether the first model should target CPU or GPU inference.
- Add runtime selection and document the model's setup and hardware requirements.
- Keep inference off the session's async executor. Send controls and video
  over the same direct MoQ session and verify that the latency measurement
  tracks the first displayed frame reflecting the input.

## Closes

- [#9571](https://github.com/moq-dev/moq/issues/9571) - proposal to contribute a relay-free MoQ demo for real-time AI world models

## Related

- [MoQ Boy](/demo/boy/) and [CARLA](/demo/carla/README.md) - the existing demos that send input upstream, both through a relay
