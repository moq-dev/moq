# [S] Size the live HLS segment grid to at least one GOP

## Goal

A live HLS broadcast's segment grid is at least as long as every GOP its publisher knows of when it declares the grid, so a multi-rendition `hls.js` player stays on the high rendition, and every edge still derives the same `EXT-X-MEDIA-SEQUENCE` from timestamps alone.

Boundaries: the grid never changes once declared. A GOP that turns out longer afterwards still overruns it and lists `EXT-X-GAP`, with a warning naming both lengths, as the hang draft's [Interval](/drafts/draft-lcurley-moq-hang.md) section allows. Finished recordings are done ([moq-dev/moq#14015](https://github.com/moq-dev/moq/pull/14015)).

## Plan

Decided 2026-12-25 (maintainer, on [moq-dev/moq#14015](https://github.com/moq-dev/moq/pull/14015)): ✅ require the live segment grid to be at least one GOP long, which keeps `EXT-X-MEDIA-SEQUENCE` agreement across edges stateless (rejected: counting live `EXT-X-MEDIA-SEQUENCE` apart from the grid; leaving live unchanged).

Measured there in Chromium with `hls.js` 1.7.5 and 3 s GOPs on a 2 s grid: 6 of 6 live runs starting on the high rendition hit `fragGap` at the first covered slot and stayed low. 2 s GOPs had none.

The edge already does its part: `segment_length` (`rs/moq-hls/src/export/grid.rs:72`) is the smallest multiple of `sync.interval` of at least 1 s, and `sync.interval` promises the longest GOP. The grid is too short only when that promise is, as in the repro, whose fixture seeds 2 s over 3 s GOPs. So fix the declaration, not the playlist:

- **Raise a short explicit interval.** As the first catalog publishes, `State::settle` (`rs/moq-mux/src/catalog/producer.rs:221`) keeps the publisher's own `sync.interval` even when a member's hint or measured group is longer. Declare the longest instead, counting every hint known by then even while the track set is unsettled: `Intervals::open` returns `None` for a lone hinted track. A longer explicit interval stands, and nothing changes after that publish.
- **Warn on what comes too late.** `Intervals` (`rs/moq-mux/src/catalog/interval.rs`) tracks only what it would have declared itself, so a GOP longer than an explicit interval never warns. Give it the published interval, so any longer GOP warns once against the real grid.
- **Leave the rest.** A measured interval already waits for a whole group. `@moq/publish` declares its longest `join` and caps later keyframe intervals at it.
- **Document it.** `doc/bin/hls.md` and `export::Config::fallback_interval` say an interval shorter than the longest GOP makes `hls.js` drop quality, and to set at least the encoder's maximum keyframe interval.

Verify:

- `rs/moq-mux/src/catalog/interval/test.rs` and the catalog producer tests: a short explicit interval is raised by a hint, a lone hinted track's included, and by a group measured before the first publish, a longer one stands, a published one never changes, and a late longer GOP warns once.
- `long_gops` (`rs/moq-hls/tests/integration/player.rs`, `test/video/long-gops.browser.ts`): add a live broadcast of 3 s GOPs whose importer declares the interval, and assert it plays from the high rendition to the end with no `fragGap`. Keep the 2 s-seeded broadcast, which still covers overruns.
- Two exporters joining that broadcast at different times list the same segment under the same `EXT-X-MEDIA-SEQUENCE`.
- Run `just rs hls-conformance`, `just test hls-player`, `just api-diff --deny --changed=origin/main`, and `just check`.

Public API: none (an explicit `sync.interval` shorter than a known GOP is raised). Wire: none.

## Related

- [moq-dev/moq#14021](https://github.com/moq-dev/moq/issues/14021) - `hls.js` never returns to a recorded rendition after its leading gaps
