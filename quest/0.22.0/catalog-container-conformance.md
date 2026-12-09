# [S] Fix catalog and container conformance bugs in @moq/watch, moq-mux, moq-msf, and @moq/hang

## Goal

Fix lone `displayAspectWidth`/`displayAspectHeight` handling in `@moq/watch`, filter disabled video renditions in `moq-mux`'s `to_msf_media`, reject duplicate JSON member names in `moq-msf`, and guard safe-integer overflow in `@moq/hang`'s `cts` container.

Non-goals: pulling `mpegts` into `rs/hang::Catalog<()>`, changing `fmp4` multi-track `trun` parsing or `@moq/hang` CMAF timescale conversion, changing `@moq/watch`'s browser-lenient MSF skipping (`quest/m3/msf-rendition-validation.md`), or changing `kio::clock::Wall`'s year-2554 range.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11189](https://github.com/moq-dev/moq/issues/11189)): ✅ fix items 1, 2, 3, and 5 here in `0.22.0`, fold item 4 (PCM `description` and `bitrate` validation) into [hang04-validation-parity](/quest/m3/hang04-validation-parity.md), and drop item 6's non-bugs/intentional cross-language boundaries (rejected: adding strict JS CMAF timescale equality).

1. **`@moq/watch` lone `displayAspectWidth` / `displayAspectHeight` (`js/watch/src/video/{supported.ts:45-52,decoder.ts:1076-1085}`)**: Only forward `displayAspectWidth` and `displayAspectHeight` to WebCodecs when *both* are defined, ignoring a lone field instead of triggering a WebCodecs `TypeError` (`draft-lcurley-moq-hang.md:254`).
2. **`moq-mux` `to_msf_media` disabled video renditions (`rs/moq-mux/src/catalog/producer.rs:1810-1843`)**: Skip `!config.enabled` video renditions (matching audio at `:1847`) and exclude disabled video renditions from `has_multiple_video` (`:1810`).
3. **`moq-msf` duplicate JSON keys (`rs/moq-msf/src/lib.rs:269`)**: Reject duplicate JSON member names in `Catalog::from_str` (matching `js/msf/src/catalog.ts:244` and `rs/hang/src/catalog/root.rs:233,239`, keeping `serde_json::Error` return type).
4. **`@moq/hang` `cts` safe-integer overflow (`js/hang/src/container/cts.ts:38`)**: Check that `timestamp.value + cts` stays within `0..=Number.MAX_SAFE_INTEGER` (or use `BigInt` check) and error loudly on overflow instead of silently losing precision.
- Add targeted unit tests for each of the four fixes across `js/watch`, `rs/moq-mux`, `rs/moq-msf`, and `js/hang`.

Public API: none. Wire: conforms to published `hang-04` and MSF catalog rules.

## Closes

- [#11189](https://github.com/moq-dev/moq/issues/11189)

## Related

- [Reconcile hang-04 catalog validation and codec parsing edge cases](/quest/m3/hang04-validation-parity.md) - owns item 4 (PCM `description` and `bitrate` validation)
- [MSF rendition validation](/quest/m3/msf-rendition-validation.md) - settled browser-lenient vs gateway-strict MSF validation boundary
