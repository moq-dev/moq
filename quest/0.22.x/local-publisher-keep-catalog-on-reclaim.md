# [S] Keep a local publisher's catalog last when reclaiming live edges

## Goal

A local publisher past its live-edge memory limit gives up its catalog last, dropping unsubscribed media edges before taken frames on higher-priority local tracks that have no upstream refill, while still shedding taken frames before owed frames for lagging subscribers.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12964](https://github.com/moq-dev/moq/issues/12964)):
- ✅ Keep a local publisher's catalog last when reclaiming live edges past its memory limit, dropping unread media first (rejected: closing as an extreme edge case).

Verified evidence:
- `rs/moq-net/src/model/cache.rs:1278` (`Edges::reclaim`) runs an unranked pass over `inner.taken` at `:1288` (`track.shed_taken()`) before the priority-and-age ranked pass over `inner.order`.
- Because the catalog is the first frame every viewer reads, its track enters `inner.taken` immediately and is shed first despite carrying the highest track priority. Unlike a relay copy (whose subscriber registers a fill handler via `request.requests()` at `rs/moq-net/src/lite/subscriber.rs:8166` or `rs/moq-net/src/ietf/subscriber.rs:4709,5955`), an in-process or ingested local publisher has no fill handler (`!Fills::has_handlers()` at `rs/moq-net/src/model/track/fill.rs:626`) and therefore no upstream to refetch from, so late viewers receive `StreamError::Evicted` for the catalog until the publisher next republishes it.
- Existing test `taken_frames_pay_before_owed_ones` (`rs/moq-net/src/model/track/test.rs:16713`) uses handler-less `Producer` tracks and asserts that already-taken frames on a higher-priority track are shed before frames still owed to a lagging subscriber on a lower-priority track. Exempting all handler-less tracks from the taken pass would invert that rule and break the test.
- Do not key off `Link::Local`: `Link::Local` covers both in-process producers and client sessions publishing to a relay (`rs/moq-net/src/model/origin.rs:2327`), and a relay's default 256 MB live-edge budget applies to those client-session `Link::Local` copies (`rs/moq-net/src/lite/session.rs:314`, `rs/moq-relay/src/limits.rs:77,146`), which must keep taken-first shedding.
- Ingested gateways receive the live-edge limit via open PR [moq-dev/moq#12886](https://github.com/moq-dev/moq/pull/12886); open PR [moq-dev/moq#12878](https://github.com/moq-dev/moq/pull/12878) also edits `rs/moq-net/src/model/cache.rs`.

Guidance:
1. Discriminate by whether the track has an upstream fill handler (`Fills::has_handlers()` at `rs/moq-net/src/model/track/fill.rs:626`, shared into `cache::Track` alongside `refly` via `Fills::share_refly` at `:577` / `rs/moq-net/src/model/cache.rs:1883` so `Report::took` / `Edges::reclaim` can read it without locking the track) and treat "unread" as edges with no subscriber. For handler-less tracks (`!has_handlers()`), shed unsubscribed edges first (in priority-and-age order), then taken frames, then owed/subscribed edges (in priority-and-age order). That drops unsubscribed media before a taken catalog while preserving `taken_frames_pay_before_owed_ones` (`rs/moq-net/src/model/track/test.rs:16713`), which must continue to pass.
2. Keep the taken-first pass unchanged for tracks with a fill handler (including client-session `Link::Local` copies on a relay as well as `Link::Peer` / `Link::Upstream` copies), whose evicted frames can still be refetched from upstream.
3. Add `moq-net` regression tests covering: (a) an in-process local publisher (no fill handler) under a small live-edge budget publishing a high-priority catalog track that a viewer reads followed by lower-priority unsubscribed media tracks past the budget, asserting the unsubscribed media pays first and a late viewer still reads the catalog instead of `StreamError::Evicted`; (b) a `Link::Local` copy with a fill handler (client-session relay ingest), asserting it keeps taken-first shedding; (c) verifying `taken_frames_pay_before_owed_ones` still passes (lagging subscriber on a lower-priority handler-less track keeps its owed frame ahead of a caught-up higher-priority track's taken frame); and (d) the ingested FLV scenario from #12964 once #12886 lands.
4. Verify with `just test rs` and `just ci`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#12886](https://github.com/moq-dev/moq/pull/12886) merges (adds the live-edge memory limit to ingested local publishers); check the PR is merged.

## Closes

- [#12964](https://github.com/moq-dev/moq/issues/12964)
