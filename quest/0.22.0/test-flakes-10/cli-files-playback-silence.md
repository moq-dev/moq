# [M] Make CLI file playback audio checks schedule-independent

## Goal

`integration::files::files_play_back_directly_and_through_a_relay` in `rs/moq-cli/src/integration/files.rs` proves non-silent audio playback on both the Unix and WebTransport paths without depending on a loaded host delivering a two-second tone before the player's wall-clock schedule passes it. The test still fails when Opus encoding, transport, decoding, or WAV playback produces silence.

Non-goals: removing the loudness invariant; lowering `loudest > i16::MAX / 8`; raising `TIMEOUT`; adding retries or fixed sleeps; hiding a broken audio path behind a length-only assertion; changing public APIs or wire behavior.

## Plan

Imported 2026-12-26 from [moq-dev/moq#14266](https://github.com/moq-dev/moq/issues/14266). The failure appeared on three unrelated pull requests, including [moq-dev/moq#14214](https://github.com/moq-dev/moq/pull/14214) and [moq-dev/moq#14231](https://github.com/moq-dev/moq/pull/14231), while the player exited successfully and wrote a long but silent WAV.

### Code context

- `rs/moq-cli/src/integration/files.rs:16-20, 84-108, 253-263` creates exactly two seconds of a 440 Hz tone and paces it through `import raw`; the `raw` helper uses `--demand`, so the source begins once a player wants a track.
- `rs/moq-cli/src/integration/files.rs:122-203` starts one real player process with both `--output-video` and `--output-audio`, waits for it to exit, then checks the WAV has at least `SAMPLES` frames and that `loudest > i16::MAX / 8`.
- `rs/moq-cli/src/integration/files.rs:268-324` runs the same process flow directly over a Unix socket and through a real relay. `kio::clock::timeout` bounds process hangs, but media pacing and the player's playout clock use host time.
- `rs/moq-audio/src/playout.rs:90-101` sets the default late-skip threshold to `DEFAULT_STRETCH = 200 ms`, while `rs/moq-audio/src/bus.rs:83,1193` bounds mixed PCM retention to 200 ms. After a scheduler stall, the driver can catch up in one step, the WAV writer in `rs/moq-cli/src/play/file.rs:667` pads a `Block.position` gap with silence, and the manifest need not report that loss as `skips` or `trimmed`.
- `rs/moq-cli/src/play/args.rs:146-151` documents that the output WAV starts at the player's clock and includes silence. A late combined player can therefore write enough frames while skipping the whole tone, which is the silent-WAV signature in #14266.

### Approach

1. **Reproduce with diagnostics and a controlled delay**: record the player's audio metrics, the source's start and finish events, each WAV block position, and the writer's inserted silence while running the focused integration test. Inject a deterministic post-demand and post-start stall in an in-process `kio::clock::Manual` test or source fixture, never by loading the host. Distinguish the `DEFAULT_STRETCH` late-skip path from the PCM-retention gap by comparing the positions handed to the WAV writer, and verify that the current combined process can reach a silent WAV without a process timeout.
2. **Separate the audio playout check from video scheduling without a demand race**: retain the existing combined publisher/player pair for each direct and relayed transport, and add an audio-only player with its own `import raw --audio-file` publisher. Each isolated publisher then has exactly one demanded track, so a player cannot start the source before the track it checks is ready. The combined process keeps the Y4M stamps, video manifest checks, WAV sample-count check, and strict `loudest > i16::MAX / 8` assertion. The isolated audio process has video disabled and repeats the same sample-count and loudness assertions. Keep each publisher alive until its player has written the final manifest, and report the transport and medium in each failure. This removes software H.264 decoding and frame presentation from the isolated audio process while preserving simultaneous A/V coverage.
3. **Make the result independent of host scheduling without adding a shipped hook**: use the existing `--delay` and `--stretch` controls, selected from the measured stall and bounded by their existing limits, so both WAV-producing child invocations have enough playout margin without raising `TIMEOUT` or retrying. Add the deterministic regression under `rs/moq-cli/src/play/file/test.rs` using its existing paused-clock file harness and `kio::clock::Manual`. Advance through a post-start stall within the selected delay and stretch margin, assert that the tone reaches the WAV, and compare `Block.position` gaps so the test distinguishes expected playout padding from dropped media. Keep the strict `loudest > i16::MAX / 8` assertion on both WAVs, so a regression that mutes audio only when video output is enabled remains visible in the combined case.
4. **Keep the failure signal meaningful and verify both transports**: make the shared round-trip helper report which transport, player, medium, and WAV failed. Add a focused negative check or mutation of the audio output path that leaves `loudest == 0` and is caught by the same assertion. Run the direct and relay cases repeatedly on an ordinary host, including a controlled post-start stall for the combined case, confirm the video stamps, tail, manifest, sample count, and non-silence checks remain intact, and record focused timings and metrics. The test must continue to fail on a genuinely silent Opus or playback path without adding retries, raising `TIMEOUT`, or masking a late-audio failure as a successful sample count.

Public API: none. Wire: none.

## Closes

- [#14266](https://github.com/moq-dev/moq/issues/14266)
