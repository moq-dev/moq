# [S] Fuzz camera-controlled DESCRIBE SDP and SETUP/PLAY responses in moq-rtsp

## Goal

Add a `cargo-fuzz` target exercising `moq-rtsp` against mutated camera-controlled DESCRIBE SDP bodies and SETUP/PLAY response headers, asserting clean termination on camera hangup and catalog/track consistency, wired into Nightly/Weekly fuzzing with checked-in regression replays.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12389](https://github.com/moq-dev/moq/issues/12389) (follow-up from [moq-dev/moq#12316](https://github.com/moq-dev/moq/pull/12316)).

Decided 2026-12-17 (maintainer, /quest-import): ✅ Plan a separate follow-up `cargo-fuzz` quest sequenced after `quest/0.22.x/fuzz-gateway-parsers.md` (`#12316`) rather than folding into `#12316` or closing (rejected: fold into `#12316`, Close/rely on upstream `retina`).

The `rtsp` target being added by the required `fuzz-gateway-parsers` quest (`#12316`) drives `moq_rtsp::fake` with scripted RTSP responses and only mutates RTP/RTCP after PLAY, leaving `retina`'s DESCRIBE SDP and SETUP/PLAY response handling unmutated (upstream `scottlamb/retina` fuzzes RTSP message parsing and H.264/H.265 depacketizers, not camera-supplied DESCRIBE SDP bodies).

Guidance:

- Feed mutated DESCRIBE SDP bodies plus SETUP and PLAY response headers through `moq_rtsp::fake` (or an equivalent mock camera harness) into the real `moq-rtsp` client.
- Keep the `rtsp` target invariants: pulling terminates cleanly once the camera hangs up, and every rendition advertised in the catalog corresponds to a published track.
- Follow the gateway fuzz target layout established by `quest/0.22.x/fuzz-gateway-parsers.md` (`fuzz/fuzz_targets/moq-rtsp/`, `fuzz/Cargo.toml`, regressions under `rs/moq-rtsp/fuzz/regressions/`, Nightly/Weekly matrix, and `just check` replay). Report any upstream `retina` bugs filed.

Public API: none. Wire: none.

## Required

- [Gateway and format parsers have fuzz targets](/quest/0.22.x/fuzz-gateway-parsers.md) - establishes the `moq-rtsp` fuzz harness and `moq_rtsp::fake` entry point this target extends

## Closes

- [#12389](https://github.com/moq-dev/moq/issues/12389)
