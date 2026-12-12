# [S] Fix MPEG-TS passthrough discontinuity overwrite and catalog validation gaps

## Goal

Preserve `Start::Discontinuity` over `Start::RandomAccess` in `moq-mux` MPEG-TS passthrough, validate MPEG-TS catalog PIDs, canonical `si` keys, and mutually exclusive `verbatim`/`pesPacket` flags on decode, and reject `passthrough.track` and undecoded-track collisions with `video`, `audio`, and `text` renditions in both `moq-mux` and `@moq/hang`.

Non-goals: changing the `moq-mpegts-01` wire or catalog schema.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11190](https://github.com/moq-dev/moq/issues/11190)): ✅ fix all five verified MPEG-TS passthrough and catalog validation gaps together in `0.22.0` across Rust and JS.

1. **Passthrough discontinuity overwrite (`rs/moq-mux/src/container/ts/passthrough.rs:502-513`)**: When `pcr_pid == access_pid`, `self.clock(raw, at)?` returns `Some(Start::Discontinuity)` (`:602`), then `:511-513` unconditionally overwrites `start = Some(Start::RandomAccess)`. Preserve `Start::Discontinuity` over `Start::RandomAccess` so PCR breaks never set `randomAccess: true` (`draft-lcurley-moq-mpegts.md:256`).
2. **Passthrough track collision with Hang renditions**: Reject catalogs whose `mpegts.passthrough.track` matches any `video`, `audio`, or `text` rendition in both `rs/moq-mux/src/container/ts/{catalog.rs,release.rs}` and `js/hang/src/catalog/root.ts:25-29,80,184-189` (`draft-lcurley-moq-mpegts.md:236`).
3. **Canonical `mpegts.si` keys (`rs/moq-mux/src/container/ts/catalog.rs:354,378`)**: Reject leading zeros (except `"0"` where valid), `+` prefixes, and out-of-range or reserved PIDs (`0`, `0x1FFF`, `> 8191`) when parsing `si` PID and `table_id` keys (`draft-lcurley-moq-mpegts.md:139,150`).
4. **Catalog PID range & dual-carriage validation (`rs/moq-mux/src/container/ts/{catalog.rs,export.rs}`)**: Validate `pcr_pid`, `pmt_pid`, and track `pid` (`1..=8190`, excluding `0` and `0x1FFF`) and reject tracks setting both `verbatim` and `pes_packet` during catalog deserialization/validation; stop `Export` (`export.rs:2710-2768`) from silently reassigning PID `0`/`0x1FFF` or passing `pid > 0x1FFF`.
5. **Ambiguous text tracks (`rs/moq-mux/src/container/ts/export.rs:5758-5771`)**: Include `catalog.text.renditions` alongside `video` and `audio` in `Export::reject_ambiguous_tracks`.
- Add regression tests for all five cases in `rs/moq-mux` and `js/hang`.

Public API: none (rejects malformed catalogs/fixes runtime flag overwrite). Wire: conforms to published `moq-mpegts-01`.

## Closes

- [#11190](https://github.com/moq-dev/moq/issues/11190)
