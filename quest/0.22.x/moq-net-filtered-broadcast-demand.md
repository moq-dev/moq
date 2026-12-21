# [S] Add track-filtered broadcast demand in moq-net and @moq/net

## Goal

`moq-net` and `@moq/net` let a broadcast publisher watch demand with a track-name filter (such as excluding meta-tracks like `.kixel.*`) covering both open tracks and pending on-demand track requests on lazy pipelines, without breaking existing `broadcast::Producer::demand()`.

## Plan

Imported 2026-12-20 from [#12675](https://github.com/moq-dev/moq/issues/12675).

Decided 2026-12-20 (afk, `/quest-afk`): ✅ expose a filtered `broadcast::Demand` (for example, `demand_excluding` / `demand_where` on `broadcast::Producer`, mirrored in `@moq/net`) covering both open tracks and pending on-demand requests rather than adding `track::Consumer::demand()` alone (rejected: `track::Consumer::demand()` alone misses pending on-demand track requests on lazy pipelines and forces hosts to track `broadcast::Consumer::tracks()` manually).

Steps:
- In `rs/moq-net/src/model/broadcast.rs`, add an additive filtered demand constructor on `broadcast::Producer` (keeping `Producer::demand()` and `broadcast::Demand` unchanged under `phase = "additive"`). Apply the filter consistently to both `state.tracks` (initial snapshot, watcher spawning in `poll_cached`, and `wanted()`) and pending `state.requests` so subscribers or on-demand requests for excluded tracks never flip `wanted()` or wake `poll_wanted_changed()`.
- Mirror `broadcast.Demand` (both unfiltered and filtered) on `Broadcast.Producer` in `js/net/src/broadcast.ts` per Cross-Package Sync, covering open tracks and pending on-demand requests while staying strictly additive under `just api-diff --deny`.
- Add Rust and JS tests covering: excluded meta-track subscribers keep `wanted == false`; non-excluded track subscribers toggle `wanted` true then false; pending on-demand requests obey the filter on lazy broadcasts; and existing unfiltered `Producer::demand()` behavior stays unchanged.

Public API: additive filtered `broadcast::Demand` constructor on `moq_net::broadcast::Producer` and matching additive `Broadcast.Demand` / `Broadcast.Producer.demand` API in `@moq/net`. Wire: none.

## Closes

- [#12675](https://github.com/moq-dev/moq/issues/12675)
