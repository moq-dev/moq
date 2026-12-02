# [S] Fix moq-ffi audio_groups_close_at_one_hundred_milliseconds merge-queue flake

## Goal

`moq-ffi`'s `test::audio_groups_close_at_one_hundred_milliseconds` passes reliably under CPU contention without raising timeouts or adding retries.

Non-goals: changing the 100 ms audio group duration contract in `moq-ffi` or `moq-mux`.

## Plan

Filed from [moq-dev/moq#10274](https://github.com/moq-dev/moq/issues/10274) into [test-flakes-5](/quest/m3/test-flakes-5/README.md) per [quest/README.md](/quest/README.md)'s merge-queue flake rule (timed out waiting for a group in the merge queue on [moq-dev/moq#10055](https://github.com/moq-dev/moq/pull/10055), which did not touch `moq-ffi`, while passing 10/10 locally).

Steps (following [test-flakes-5](/quest/m3/test-flakes-5/README.md)'s rules):
- Reproduce first by slowing only the code under test (pin to one core with `taskset` or inject a delay; never load the host's CPU).
- Identify the wall-clock assumption or scheduling race in `test::audio_groups_close_at_one_hundred_milliseconds` (or the audio group closing path it exercises) and fix the root cause: prefer a paused/mock clock or event-driven synchronization over wall-time sleeps or deadlines.
- Confirm the test passes deterministically under `taskset -c 0` and `cargo nextest run -p moq-ffi`.

Public API: none. Wire: none.

## Closes

- [#10274](https://github.com/moq-dev/moq/issues/10274)
