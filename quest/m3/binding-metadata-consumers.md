# [S] Binding consumers release their demand on cancel, and C metadata reads past a stalled group

## Goal

Cancelling a binding track or metadata subscription removes its ranges and priority from the
track's demand at once, as its docs promise, and libmoq's metadata callbacks keep delivering
later groups' headers while one group stalls.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive review of [moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793).
The fixing PR lists it under `## Caused by` and adds a test per bug.

- **Cancel leaves the ranges registered.** `MoqMetaConsumer::cancel`
  (`rs/moq-ffi/src/consumer.rs:804`) drops only the cursor; the retained `control` holds a strong
  `Preferences` clone (`rs/moq-net/src/model/track.rs:13533`), so its ranges stay in the aggregate
  until the handle is destroyed (`rs/moq-net/src/model/track/demand.rs:1166`), against the
  documented "released here, not when the handle is". While another reader keeps the copy open,
  the cancelled handle keeps asking for history and applying its priority. `MoqTrackConsumer`
  (`consumer.rs:549`, `:685`) has the same flaw. Hold the `Control` in the same cancellable state
  as the cursor, so `cancel()` drops both and later `update()` or `refresh()` returns
  `Cancelled`. Caused by [moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793) (found by
  reviewer).
- **A stalled C metadata group blocks later groups.** `run_meta`
  (`rs/libmoq/src/consume.rs:1180-1238`) reads each group's headers to its end before polling for
  the next, and `meta::Subscriber` (`rs/moq-net/src/model/meta.rs:106`) is a plain
  `track::Subscriber`, so with a history or unbounded live range a group stalled mid-stream holds
  back callbacks for groups that already arrived. Read metadata as `run_raw` does
  (`consume.rs:928`), through `track::Ordered` or its metadata equivalent, delivering a skipped
  group as `MOQ_RAW_READ_GAP` while keeping frame order within each group. Caused by
  [moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793) (found by reviewer).

Public API: libmoq may deliver `MOQ_RAW_READ_GAP` to metadata callbacks, a behavior change its
header documents; no signature changes. Wire: none.
