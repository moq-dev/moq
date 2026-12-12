# [S] Fix catalog conformance bugs in @moq/watch, moq-mux, and moq-msf

## Goal

Fix lone `displayAspectWidth`/`displayAspectHeight` handling in `@moq/watch`, filter disabled video renditions in `moq-mux`'s `to_msf_media`, and reject duplicate JSON member names in `moq-msf`.

Non-goals: pulling `mpegts` into `rs/hang::Catalog<()>`, changing `fmp4` multi-track `trun` parsing or `@moq/hang` CMAF timescale conversion, adding a redundant safe-integer check in `@moq/hang`'s `cts` container (`Time.Timestamp` at `js/net/src/time.ts:42` and `Moq.Varint.decode` already throw past `Number.MAX_SAFE_INTEGER`), changing `@moq/watch`'s browser-lenient MSF skipping (`quest/0.22.0/msf-rendition-validation.md`), or changing `kio::clock::Wall`'s year-2554 range.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11189](https://github.com/moq-dev/moq/issues/11189)): ✅ fix `@moq/watch` lone `displayAspect*`, `moq-mux` `to_msf_media` disabled video filtering, and `moq-msf` duplicate JSON keys here in `0.22.0`, fold PCM `description` and `bitrate` validation into [hang04-validation-parity](/quest/0.22.0/hang04-validation-parity.md), and drop the remaining non-bugs/intentional cross-language boundaries (and the already-enforced `cts` overflow check) (rejected: adding strict JS CMAF timescale equality).

1. **`@moq/watch` lone `displayAspectWidth` / `displayAspectHeight` (`js/watch/src/video/{supported.ts:45-52,decoder.ts:1076-1085}`)**: Only forward `displayAspectWidth` and `displayAspectHeight` to WebCodecs when *both* are defined, ignoring a lone field instead of triggering a WebCodecs `TypeError` (`draft-lcurley-moq-hang.md:254`).
2. **`moq-mux` `to_msf_media` disabled video renditions (`rs/moq-mux/src/catalog/producer.rs:1810-1843`)**: Skip `!config.enabled` video renditions (matching audio at `:1847`) and exclude disabled video renditions from `has_multiple_video` (`:1810`).
3. **`moq-msf` duplicate JSON keys (`rs/moq-msf/src/lib.rs:269`)**: Reject duplicate JSON member names in `Catalog::from_str` (matching `js/msf/src/catalog.ts:244` and `rs/hang/src/catalog/root.rs:233,239`, keeping `serde_json::Error` return type).
- Add targeted unit tests for each of the three fixes across `js/watch`, `rs/moq-mux`, and `rs/moq-msf`.

Public API: none. Wire: conforms to published `hang-04` and MSF catalog rules.

## Closes

- [#11189](https://github.com/moq-dev/moq/issues/11189)

## Related

- [Reconcile hang-04 catalog validation and codec parsing edge cases](/quest/0.22.0/hang04-validation-parity.md) - owns PCM `description` and `bitrate` validation from `#11189`
- [MSF rendition validation](/quest/0.22.0/msf-rendition-validation.md) - settled browser-lenient vs gateway-strict MSF validation boundary
