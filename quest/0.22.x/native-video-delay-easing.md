# [M] Ease native video onto a higher playout delay

## Goal

When the shared playout delay rises, as when audio joins on a Bluetooth output,
native video plays at 90% speed until it reaches the new delay instead of
freezing. Audio, subscriptions, and buffers still follow the target at once, and
so does video for a rise in device latency while audio is sounding.

Non-goals: easing a fall in the delay, and changing fixed delays.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ add a separate video
presentation schedule to `moq_mux::sync` and leave `due()` as the audio and
target deadline (rejected: making `due()` depend on the track kind).

This is the native easing that the A/V smoothness work deferred until
measurements showed a need. They now do: a cold join on a 200 to 300 ms output
holds one picture for 320 to 420 ms.

Match how `setDelay()` and `wait()` in `js/watch/src/sync.ts` ease a rise,
including their limits: a rise of up to 500 ms eases, or up to the smaller of
500 ms and the audio stretch bound while audio is sounding, and a larger one
applies at once.

- **Schedule**: give video its own due time and change notification beside
  `Consumer::due` and `poll_changed`. A presenter asleep on a picture must wake
  when easing starts, is retargeted, or is cancelled. A second rise continues
  from the current position.
- **Inputs**: `sync::Delay` holds the output latency inside `extra`
  (`rs/moq-audio/src/playout.rs:412`), and its public fields mean adding one
  breaks callers. Report the device part, whether audio is sounding, and its
  stretch bound (zero turns easing off only while audio is sounding) through new
  `Track` methods.
- **Readers**: move picture selection and the wakeups tied to it in
  `rs/moq-watch/src/video/` (`frames.rs:126` and `147`, `decode.rs:83` and
  `496`) to the video schedule. `Consumer::present` picks pictures off `due()`,
  so give the video schedule its own. Audio, `position()`, and buffer budgets stay on
  the target.

Test in `moq-mux` on a manual clock: a cold join with and without stretch, a
device rise before and while sounding, a network rise while sounding with and
without stretch, a second rise partway, a rise past the limit, and a reset.
Assert that no picture is held longer than its duration at 90% speed while
easing, that the other rises apply at once, and that audio deadlines are
unchanged.

https://github.com/moq-dev/moq/pull/12847 is not a prerequisite, since those
tests need none of its harness. If it has merged, also tighten the bound in its
`a_cold_join_on_a_bluetooth_output_sounds_in_sync`
(`rs/moq-audio/src/playout/tests.rs`), which pins today's freeze; otherwise
measure a cold join through `moq-watch`. Describe native easing in
`doc/concept/audio-jitter/SPEC.md`.

Public API: additive on `moq_mux::sync`. Wire: none.

## Closes

- [#12888](https://github.com/moq-dev/moq/issues/12888)
