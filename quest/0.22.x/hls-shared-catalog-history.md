# [M] Share bounded catalog history across HLS rendition watchers

## Goal

Read and parse the bounded catalog history needed by the longest rendition reach once per `moq-hls` broadcast, then let each joining rendition look up its own last config switch locally. Every rendition keeps its existing timeline anchor and live-edge fallback behavior while a 256-rendition broadcast avoids parsing the same catalog updates once per rendition.

Memory stays bounded by compact state for the catalog's existing 256-rendition limit. Untimed catalogs, embedder-supplied catalogs, missing switch updates, and catalog read failures keep their current semantics.

## Plan

Decided 2026-12-26 (triage, `/quest-import` of [moq-dev/moq#14268](https://github.com/moq-dev/moq/issues/14268)): ✅ move the bounded catalog-history read and parse into the broadcast's shared watcher, with a local per-rendition lookup. Rejected retaining one independent `History` task per rendition because it repeats the same subscription, fetch, and parse work. Rejected an unbounded catalog snapshot cache because a long-lived broadcast could turn the optimization into peer-controlled memory growth.

Verified state on `main`:

- `Since` in `rs/moq-hls/src/export/rendition/since.rs:23-60` creates a `Subscribing`, reads the newest catalog update, constructs a `History` over `rendition.reach()`, and parses the updates for one rendition. Its `MAX_CHANGES` and cooperative budget bound one scan, but 256 joins repeat the scan.
- `WatchMedia` enters `Since` independently at `rs/moq-hls/src/export/rendition/watch.rs:281-303`, then converts the returned timestamp into `follow.after` before joining media.
- The shared catalog watcher in `rs/moq-hls/src/export/watch.rs` already owns the catalog subscription and synchronizes every rendition through `renditions::Producer` and its `Fanout`. PR [#13977](https://github.com/moq-dev/moq/pull/13977) introduced the per-rendition history lookup this quest consolidates.

Implementation and verification:

1. Add a per-broadcast bounded history summary owned by `Fanout` and driven by `WatchCatalog`. While one shared scan reaches back far enough for the longest current `Rendition::reach()`, parse each update once and retain only compact per-rendition state such as the current config identity, last-switch timestamp, and known or unknown status. Bound the entries by the existing 256-rendition catalog limit in `rs/moq-hls/src/export/limit.rs`, evicting keys absent from the newest catalog, so the cache never retains full catalogs or grows with broadcast history. Do not evict a key merely because an intermediate update omits it. If a key is relisted after it was evicted, start at its relist boundary or return `Unknown`, never `Whole`. Reuse `MAX_CHANGES` and the cooperative polling budget for the scan. If a later rendition needs a longer reach, extend that one shared scan to the boundary rather than starting one scan per rendition.
2. Replace `Since`'s per-rendition `Subscribing` and `History` states with a lookup against the shared summary. Preserve the existing `config_of` and `reads` filtering, ignore measurement-only changes, and return the same `Whole`, `From`, and `Unknown` outcomes. Each `WatchMedia` still sets its own `follow.after` from its own config transition and joins the same media reach. Untimed tracks and embedder catalogs continue to skip the history lookup.
3. Keep errors and incomplete history conservative. A failed shared read, a missing transition, or a key absent from the bounded summary marks that rendition `Unknown` and falls back to the existing live-edge behavior, while an ended broadcast keeps the whole held window. Replace compact summaries as updates arrive and evict keys outside the current catalog set, so neither full catalog values nor old history accumulate for the life of the broadcast.
4. Add a deterministic 256-rendition benchmark with shared catalog updates and includes. Assert that the catalog history is subscribed and parsed once per broadcast, that every rendition receives the same correct last-switch anchor, and that the compact summary stays at or below 256 entries even as updates continue. Add regression coverage for different rendition reaches, measurement-only updates, a missing switch, an untimed catalog, and a read failure. Run `just check` and the HLS conformance tests.

Public API: none. Wire: none. Stored format: none.

## Closes

- [#14268](https://github.com/moq-dev/moq/issues/14268)

## Related

- [moq-dev/moq#13977](https://github.com/moq-dev/moq/pull/13977) - introduced the per-rendition catalog history read
