# [M] Cooperatively stop moq import on Ctrl-C/SIGTERM and finish active tracks

## Goal

Sending Ctrl-C or SIGTERM to `moq import` (device capture, stdin, and multi-session ingest gateways) stops ingest, cleanly finishes active media and catalog tracks, and flushes/detaches promptly without waiting through `--linger`, while a second signal aborts immediately.

Non-goals: waiting through `--linger` on shutdown signals, adding a broadcast-level finished state on the wire, or changing `moq export` recording shutdown semantics.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [#12419](https://github.com/moq-dev/moq/issues/12419)):
- ✅ Cooperative stop across `moq import` (capture, stdin, and multi-session ingest gateways): first Ctrl-C/SIGTERM stops ingest, cleanly finishes active tracks, and flushes/detaches immediately without waiting through `--linger`; a second signal aborts immediately (rejected: waiting through full `--linger`, capture/stdin only, Close).

Culprit/context: under the track-level FIN model landed in [moq-dev/moq#12217](https://github.com/moq-dev/moq/pull/12217), a publisher that stops cleanly FINs each track and its catalog. Today `drive` in `rs/moq-cli/src/main.rs:1126` only calls `moq::stop()`, finishes recordings, and runs listener `drain`, then leaves publish tasks to `stop()` (`tasks.shutdown()`), which drops their tracks unfinished so downstream readers (`moq export`, recorders) see an abort (`Unroutable` / `Dropped`).

Steps:
- Thread a cooperative stop signal from `drive` (`rs/moq-cli/src/main.rs`) into every `moq import` task: device capture (`Publish::capture` / `capture` in `rs/moq-cli/src/publish.rs`), stdin (`Publish::run` in `rs/moq-cli/src/publish.rs`), and all multi-session ingest gateways (RTMP, SRT, RTSP, WebRTC/WHIP).
- On the first Ctrl-C/SIGTERM:
  - Stop reading new input / accepting new gateway sessions, drain in-flight media, and cleanly finish every active media track, report track, and catalog track before `drive` detaches the MoQ connection and shuts down `tasks`.
  - Skip `moq_mux::Linger` (`--linger`) on signal-initiated shutdown so `moq import` flushes and exits promptly instead of waiting through the linger window (preserving `--linger` on natural EOF).
- On a second Ctrl-C/SIGTERM during cooperative shutdown: abort immediately, matching `recordings.finish` and `drain`.
- Add automated tests in `rs/moq-cli` covering capture, stdin, and gateway imports: first signal cleanly finishes catalog and media tracks (verified by an export/reader observing `Ok(None)`), exits without waiting through `--linger`, and a second signal aborts immediately.

Public API: none (CLI shutdown behavior). Wire: none.

## Closes

- [#12419](https://github.com/moq-dev/moq/issues/12419)
