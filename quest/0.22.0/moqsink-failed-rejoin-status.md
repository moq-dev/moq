# [XS] Report error status when moqsink pads join a failed generation

## Goal

Store the generation failure reason in `moqsink`'s `Stage::Failed` so pads joining a restarted generation that opened already failed (or failed before the pad rejoined) report `track-status = error` with `track-error` populated instead of `pending`, without changing pad properties or reconnect policy.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11090](https://github.com/moq-dev/moq/issues/11090) (follow-up to [moq-dev/moq#10992](https://github.com/moq-dev/moq/pull/10992)). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped `moq-gst`.

Verified state on `main`:
- In `rs/moq-gst/src/sink/imp.rs:1319-1328`, `restart_locked` transitions `state.generation.stage` to `Stage::Failed(Some(catalog))` when `state.session.failed() && state.generation.fail()` is true and returns early.
- `rejoin_locked(&state.generation, &mut lifecycle)` (`imp.rs:1568-1580`) calls `lifecycle.reset()` (`rs/moq-gst/src/sink/request_pad.rs:367-384`), resetting `settings.status = Status::Pending` and `settings.error = None`. Because `generation.catalog()` returns `None` for `Stage::Failed`, `rejoin_locked` never calls `lifecycle.fail(...)`, even though `forward_buffer` (`imp.rs:841-842`) rejects buffers with `FlowError::Error`.
- `Stage::Failed` (`imp.rs:120`) currently does not retain the failure reason string needed by `lifecycle.fail(reason)`.

Implementation guidance:
- Carry the failure reason string in `Stage::Failed` (matching what already-attached pads receive when the session fails).
- In `rejoin_locked`, when the generation is `Stage::Failed`, transition the rejoining pad via `lifecycle.fail(reason)` and emit the property notifications so both the triggering pad and later rejoining pads report `track-status = error` and `track-error`.
- Add a regression test in `rs/moq-gst/src/sink/imp.rs` covering a pad restarting into an already-failed session and a second pad joining afterward.

Public API: none. Wire: none.

## Closes

- [#11090](https://github.com/moq-dev/moq/issues/11090)
