# [S] Merge included catalogs' text renditions in @moq/watch

## Goal

Merge included catalogs' `text` renditions alongside `video` and `audio` in `@moq/watch`'s `withIncludes` (`js/watch/src/broadcast.ts`), namespaced as `<include>/<id>` with `broadcast` references, root-ID precedence, and deduplication of already-listed renditions, so captions and `moq-transcribe` transcripts from included broadcasts appear in the player's text rendition menu and `captions` selection.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11151](https://github.com/moq-dev/moq/issues/11151) (distinct from [#10852](https://github.com/moq-dev/moq/issues/10852), which covers `moq-hls` in Rust). Placed in `0.22.x` as a Wave 1 patch-safe additive fix in `@moq/watch`.

Verified state on `main`:
- `js/watch/src/broadcast.ts:89` defines `type Rendition = Catalog.VideoConfig | Catalog.AudioConfig`, omitting `Catalog.TextConfig`.
- `withIncludes` (`js/watch/src/broadcast.ts:142-186`) merges only `video` and `audio` from included catalogs (and the comment at `broadcast.ts:268-272` reflects that omission).
- Downstream plumbing already supports included text renditions end-to-end: `Catalog.TextConfig` (`js/hang/src/catalog/text.ts:35-90`) already accepts `broadcast?: RelativeBroadcast` and `track?: string`; `filterCatalog` (`js/watch/src/broadcast.ts:76-78`) already filters `catalog.text.renditions`; `Text.Source` (`js/watch/src/text/source.ts:70-75`) reads `broadcast.out.catalog?.text?.renditions`; and `Text.Renderer` (`js/watch/src/text/renderer.ts:291, 314, 351`) already resolves `broadcast.relativeBroadcast(effect, config.broadcast)` and `Catalog.track(config, track)`.

Implementation guidance:
- Include `Catalog.TextConfig` in `Rendition` (or handle `text` symmetrically with `video` and `audio`) in `js/watch/src/broadcast.ts`.
- Merge each include's `text.renditions` in `withIncludes` with the same rules as video/audio: key as `<include>/<id>`, set `broadcast` relative to the include, never overwrite an ID published by the root catalog, and skip renditions already listed in the root catalog (matching by track/broadcast identity).
- Update the stale comment at `js/watch/src/broadcast.ts:268-272`.
- Add unit tests in `js/watch` verifying included text renditions merge into the effective catalog, root-ID precedence, duplicate suppression, and selecting/rendering an included text rendition through `Text.Source` / `Text.Renderer`.

Public API: additive behavior only (no signature or schema change). Wire: none.

## Closes

- [#11151](https://github.com/moq-dev/moq/issues/11151)
