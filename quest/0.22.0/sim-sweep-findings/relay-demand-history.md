# [M] Preserve retained history and refusals when relay demand changes under adversarial schedules

## Goal

Serve complete retained spans, keep mixed ranges active until fulfilled, and propagate upstream refusals to the right reader across route close and replacement so all four named `lite-03` and `ietf-18` relay history and refusal cases pass under random and PCT schedules with `KIO_SIM_PROBE=1`.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Replay with the epic command (`KIO_SIM_PROBE=1`) and verify under both `random` and `pct` schedules:
- `relay_upstream_close::relay_delivers_finished_tracks_after_upstream_closes` (`rs/moq-net/tests/integration/relay_upstream_close.rs:201`, `random` seed 1): lite-03 second track delivers only the last group after `Abort`.
- `finished_copy_history::a_finished_copy_fails_a_time_upstream_refuses` (`rs/moq-net/tests/integration/finished_copy_history.rs:218`, `random` seed `2429612866499654141`): upstream refusal misses the reader.
- `answer_behind_cache::an_empty_answer_fails_the_lingering_copy_ietf18` (`rs/moq-net/tests/integration/answer_behind_cache.rs:105`, `random` seed 1): `MalformedTrack` reaches subscription creation early.
- `subscribe_ranges::initial_mixed_ranges_keep_the_absolute_history` (`rs/moq-net/tests/integration/subscribe_ranges.rs:348`, `random` seed `14349151670939386953`): a `moq-transport-18` relay returns group 1 but misses live group 5 on the unfinished track.

Steps:
- Trace the exact retained span, final end, active range tracking, and pending answer before closing or replacing the route across all four cases.
- Synchronize on copy readiness where tests race route teardown, keep fixes inside `moq-net` internals with no IETF-only public API, and preserve all payload and refusal assertions.

Public API: none. Wire: none.

## Closes

- [#12047](https://github.com/moq-dev/moq/issues/12047)
