# [S] Drive moq-cli testsrc relay integration test off simulated time

## Goal

Make `moq-cli` `integration::testsrc::the_pattern_survives_a_relay` deterministic under heavy host load by driving the testsrc publish-through-relay-to-file-play path off simulated time (or unpaced media time) instead of real-time wall pacing, keeping the strict clock-overlay and whole-beep (`[4320, 5280]` samples) assertions intact.

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-11/README.md).

Decided 2026-12-28 (triage): ✅ drive the testsrc publish-through-relay-to-file-play path on in-process `kio::clock::Manual` / simulated pacing without loosening beep-length or underrun assertions (rejected: tolerating manifest-reported underruns in the audio assertion; deferring to [strict-tests/cli.md](/quest/0.24/strict-tests/cli.md) while this test flakes the landing gate today).

Evidence:

- `rs/moq-cli/src/integration/testsrc.rs:51-131`: `the_pattern_survives_a_relay` spawns real-time `moq import testsrc` and `moq play --output-video --output-audio --metrics` subprocesses against a relay; in debug builds on a busy host, real-time encoding and playback underrun (`underruns: 1, skips: 2`), chopping 100 ms beeps below `whole = wav::SAMPLE_RATE * 9 / 100..=wav::SAMPLE_RATE * 11 / 100` (`[4320, 5280]` samples at lines 128-132) and panicking the landing gate (seen in `#14741`, `#14698`).
- `rs/moq-cli/src/integration/mod.rs:25`: `Relay::start` switches to `kio::clock::host_time()`, and `rs/moq-cli/src/integration/mod.rs:60-61`: `moq()` strips `KIO_DENY_HOST_TIMERS` and `KIO_DENY_HOST_WALL`.

Steps:

1. Inspect `rs/moq-cli/src/integration/testsrc.rs` and the `import testsrc` / `play --output-video --output-audio` entry points to run the publish-through-relay-to-file-play path in process under `kio::clock::Manual` (or unpaced media time) so encoder and playout progress deterministically without real-time wall pacing or underruns.
2. Keep the strict video clock-overlay/counter verification and the whole-beep (`[4320, 5280]` samples, at least two whole beeps) assertions intact without loosening thresholds or excusing underruns.
3. Verify `the_pattern_survives_a_relay` passes deterministically under `just rs fast moq-cli the_pattern_survives_a_relay` and under constrained CPU (e.g., pinned to one core with `taskset`, never by loading the host).

Public API: none. Wire: none.

## Related

- [CLI tests stop waiting on real time](/quest/0.24/strict-tests/cli.md)

## Closes

- [#14755](https://github.com/moq-dev/moq/issues/14755)
