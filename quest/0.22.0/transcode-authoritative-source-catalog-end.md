# [S] Make source catalog terminal outcome authoritative in moq-transcode

## Goal

Make the source catalog's terminal outcome authoritative in `moq-transcode` so draining rungs finish cleanly after source offline, remote close/FIN reordering over a relay never aborts a normal end, aborted sources never finish the derivative, and a closed source holding an open catalog still ends the transcoder.

Non-goals: adding a broadcast-level finished state on the wire or changing `moq-net` broadcast close semantics.

## Plan

Context / culprit: [moq-dev/moq#12217](https://github.com/moq-dev/moq/pull/12217) moved publishers to per-track FINs without a broadcast finished state, leaving three races in `Transcoder::run`'s `source.closed()` arm (`rs/moq-transcode/src/lib.rs:207-315`):
1. Draining rungs are cut off when the source goes offline during `State::Draining` (hitting every orderly ingest whose media tail is still in flight).
2. Over a relay, `source.closed()` can win the `select!` while `State::Serving` even though the catalog already finished (`origin.rs`'s front `End` closes the broadcast while keeping in-flight subscriptions).
3. An aborted source catalog (or a source going offline before its catalog finishes) still reaches `derived.finish()`, declaring a clean derivative end the source never declared.

Steps:
- Refactor `Transcoder::run` (`rs/moq-transcode/src/lib.rs`) so an established source catalog's terminal outcome decides whether the derivative finishes:
  - Once `source.closed()` resolves while serving, read/drain the established source catalog to its terminal FIN or error before deciding whether to call `derived.finish()` and drain active rungs, rather than immediately breaking and calling `derived.finish()`.
  - Never cut off draining rungs (`State::Draining`) when the source broadcast goes offline mid-drain.
  - Leave `derived` unfinished when the source catalog aborts or closes without a clean FIN.
  - Preserve the requirement that a source going offline while holding its catalog track open still ends the transcoder (`a_closed_source_ends_the_serve_loop`, `a_source_closed_before_its_timescale_ends_the_transcoder`).
- Add regression tests in `rs/moq-transcode` covering:
  - simultaneous and reordered source close / catalog FIN, both locally and through a relay;
  - active rungs draining cleanly after the source goes offline mid-drain;
  - an aborted source catalog leaving the derivative catalog unfinished.

Public API: none (behavior fix). Wire: none.

## Closes

- [#12418](https://github.com/moq-dev/moq/issues/12418)
