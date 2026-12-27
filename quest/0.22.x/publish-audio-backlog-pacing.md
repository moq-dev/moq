# [M] Pace resumed on-demand audio backlog

## Goal

Measure current `@moq/publish` behavior when an on-demand audio rendition resumes. If the retained backlog still creates an attributable handoff silence longer than 20 ms, pace that resumed backlog across encoder turns so outgoing audio is not starved. Keep the 500 ms join headroom and avoid adding delay to cold starts. Verify the result with deterministic audio-switch tests.

A baseline that has no attributable silence above 20 ms closes the quest with the regression test and measurement recorded, without adding a pacing path. This quest does not change the wire format or public API.

## Plan

Decided 2026-12-26 (triage, `/quest-import` of [moq-dev/moq#14258](https://github.com/moq-dev/moq/issues/14258)): ✅ measure the current main behavior first, preserve `Container.HEADROOM`, and pace only a reproduced same-rendition on-demand resume. Rejected dropping the headroom because PR [#14121](https://github.com/moq-dev/moq/pull/14121) tried that trade-off and reverted it. Rejected pacing every encoder start because cold starts need their existing immediate backlog replay.

Verified state on `main`:

- `AudioEncoder` drains every retained entry synchronously in `js/publish/src/audio/encoder.ts:1571-1595`. The pipeline persists across demand churn, but `retained.resume` only marks a config change that returns to a listed track. The `audio-switch` case calls `pipeline.drain()` when demand returns without setting that field, so it cannot discriminate this handoff. A cold start can use `preroll` without any resume marker.
- `Backlog` in `js/publish/src/audio/backlog.ts:6-43` already bounds retained PCM and reports cuts, expiry, and the next frame deadline. Those semantics must stay intact while replay is split across turns.
- `Container.HEADROOM` remains 500 ms in `js/hang/src/container/join.ts:3-9`. `subscribeMedia` applies it to live joins in `js/watch/src/media.ts:14-20`, so the fix must not lower the join request or move the reader's anchor.
- The media harness's `audio-switch` case already reports the longest handoff and steady-state gaps around `EXPLAIN_GAP_MS = 20` in `test/interop/clients/js/media.ts:753-847`, but it currently treats that report as diagnostic output.

Implementation and verification:

1. Run the current `main` media harness for the on-demand audio rendition switch with the supported browser publisher and player roles. Record the longest handoff gap, the encoder and player hold diagnostics, and whether the gap is attributable to the retained backlog rather than a browser pause or delivery stall. Keep the 20 ms threshold tied to one Opus frame.
2. If the baseline reproduces an attributable gap over 20 ms, add a pipeline-local first-demand marker and refactor the replay path in `AudioEncoder.drain()`. Keep the first demand-triggered drain immediate. On later demand drains, when retained audio exists, submit at most one retained codec entry per encoder turn and yield before the next entry. Do not infer demand from `retained.resume`, which is a config-switch marker. Leave a cold start with no prior demand and its `preroll` replay on the existing immediate path, and let fresh capture and the outgoing track run between turns.
3. Preserve backlog expiry, `takeCut`, group end markers, flush waiters, and live ordering while the resumed entries are split. Keep `Container.HEADROOM` and the `subscribeMedia` delay calculations unchanged, and do not use a timer loop or drop retained frames to hide the handoff.
4. Add deterministic tests in `js/publish/src/audio/encoder.test.ts` with the fake codec and manual clock. Simulate a subscriber leaving and returning to the same pipeline with a retained backlog, assert that the first demand drain is immediate, later drains are ordered across turns, and live capture continues between batches. Assert that a cold start still drains immediately. Include expiry and cut markers in the resumed case. Re-run the media harness, record the first switch leg separately, and require the switch-back leg's handoff gap to stay at or below 20 ms when the backlog was its cause. Run `just check` and the focused JavaScript tests.

Public API: none. Wire: none.

## Closes

- [#14258](https://github.com/moq-dev/moq/issues/14258)

## Related

- [moq-dev/moq#14121](https://github.com/moq-dev/moq/pull/14121) - retained the 500 ms join headroom after testing a headroom-free switch
