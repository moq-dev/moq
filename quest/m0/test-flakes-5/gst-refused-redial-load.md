# [S] moqsrc's refused-redial test renders under load

## Goal

`moq-gst`'s `source::imp::session_tests::a_refused_redial_keeps_redialing_after_playback`
(`rs/moq-gst/src/source/imp.rs`) passes reliably inside a loaded `just check`.
It is fixed at its cause, without raising its 10 s limit.

## Plan

Seen while iterating [moq-dev/moq#9935](https://github.com/moq-dev/moq/pull/9935).
The test failed once with `1 never rendered` during a full Rust check on a busy
host. Run alone, it passes 3 out of 3 times, in 3–4 s. No change in #9935
touched it.

Reproduce it by slowing only the test: pin it to one core with `taskset`, or
add delays around the redial and render steps. Don't load the host. Then
find which wait depends on wall time or on scheduling: the redial, playback
start, or the render count. Fix that wait so it follows the test clock or an
event.

Decided 2026-11-30 (maintainer, /quest-plan): ✅ m0 test-flakes (rejected:
m3, Drop), because a flake in `just check` can turn the merge queue red.

## Related

- [moqsrc redial replay](/quest/m3/moqsrc-redial-replay.md) - the same session tests, about replaying rendered groups after a redial
