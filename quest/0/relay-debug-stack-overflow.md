# [S] Keep Relay::load and Relay::run inside the 1 MiB debug stack budget

## Goal

`Relay::load` and `Relay::run` fit inside the 1 MiB debug stack budget so `stack::debug_relay_load_and_run_fit_windows_stack` passes reliably on Linux `main` under CI features.

## Plan

Imported 2026-12-15. On Linux, `stack::debug_relay_load_and_run_fit_windows_stack` (`rs/moq-relay/tests/integration/stack.rs`) aborts with `SIGABRT` (`thread '<unknown>' has overflowed its stack`) on clean `main` (`2242cbda7f`) and interrupted local CI on [moq-dev/moq#11820](https://github.com/moq-dev/moq/pull/11820).

- Reproduce in the Linux dev shell with the CI feature set:
  `QUEST_GATE_STAGE=finish CI_STRICT=1 NEXTEST_PROFILE=ci quest gate just rs test --workspace --exclude moq-gst --features 'moq-video/capture moq-video/openh264 moq-audio/capture moq-audio/playback moq-cli/play moq-cli/openh264 moq-relay/test-support moq-net/async moq-audio/plugin-host moq-boy/openh264 moq-uring/_probe' -E 'test(debug_relay_load_and_run_fit_windows_stack)'`
- Inspect debug stack-frame / async-future sizes in `Relay::load` and `Relay::run` (checking recent `moq-relay` changes and compiler stack growth under Rust 1.96+).
- Shrink or box the oversized future/frame state off the stack (as in [moq-dev/moq#7595](https://github.com/moq-dev/moq/pull/7595)) and re-verify under the exact CI feature command above.
- Keep the 1 MiB thread stack budget in `rs/moq-relay/tests/integration/stack.rs` unchanged.

Public API: none. Wire: none.

## Hosts

- linux - reproduces under the Linux CI feature set including `moq-uring/_probe`

## Closes

- [#12014](https://github.com/moq-dev/moq/issues/12014)
