# [M] A browser on lite-07 fetches every group the relay stopped early

## Goal

Interop's `stream-credit` step passes its lite-07 cells again in Chromium and Firefox: every group the relay stops early with `TooFarBehind` comes back whole when the tab fetches it, instead of `0 frames, then NotFound: not found: group N`.

## Plan

Found 2026-12-02 by the triage of scheduled Interop [46817302001](https://github.com/moq-dev/moq/actions/runs/46817302001) (`caebaed0d3`): both lite-07 cells failed, Chromium on hundreds of `mid-*` groups ("909 groups stopped early and were fetched ... and 103 more" failures) and Firefox likewise, every one `group N stopped (TooFarBehind: lagged: frames were evicted before being read) and fetched "0 frames, then NotFound"`. The lite-06 cells passed. The 11-30 run [46510847564](https://github.com/moq-dev/moq/actions/runs/46510847564) (`87254a8bf0`) passed all four cells, so the break is in `87254a8bf0..caebaed0d3`.

Candidates in that range touching the lite-07 drop and fetch path: [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) (per-group error codes replaced by permanent skip and retryable abort), [moq-dev/moq#10138](https://github.com/moq-dev/moq/pull/10138) (`SUBSCRIBE_DROP` split into `DROP`, `SKIP`, and `OLD`), [moq-dev/moq#10186](https://github.com/moq-dev/moq/pull/10186) (its follow-up), and [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) (append-only `track::Producer`). Reproduce with `STREAM_CREDIT_PROFILE=release just test stream-credit`, bisect, and fix the side that broke: a relay that evicted the group before the fetch arrived should still answer it from upstream (`AGENTS.md`: a cache answers only what it can prove, otherwise it asks upstream), or the tab's hand-written fetch in `test/stream-credit/src/main.ts` may now ask for a group the new drop codes say is gone for good. [A reader that still wants a group reset to make room fetches it](https://github.com/moq-dev/moq/pull/11535) replaces the manual retry. Reproduce the explicit fetch separately from that automatic recovery.

Public API: none expected. Wire: none expected; if the fix changes lite-07 messages, update `drafts/draft-lcurley-moq-lite.md` in the same PR.

## Related

- [A reader that still wants a group reset to make room fetches it](https://github.com/moq-dev/moq/pull/11535) - the automatic fetch
