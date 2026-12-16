# [M] Export MSF-catalog broadcasts in moq-hls using maxGroupDuration and broadcast-name hints

## Goal

Enable `moq-hls` (`Broadcaster`, `Server`, and `moq export hls`) to serve and record broadcasts that publish an MSF catalog by adding standard MSF `maxGroupDuration` (`draft-ietf-moq-msf-02` §5.2.26) to `moq-msf` and `@moq/msf`, deriving `sync.interval` from it on MSF read in `moq-mux`, preserving unsupported MSF text packaging via `hang::catalog::Container::Unknown`, and selecting the catalog track strictly from `moq_hls::export::Config::catalog_format` or the broadcast name suffix (`.hang` / `.msf`, defaulting to Hang) without ever subscribing to both catalogs.

Non-goals: writing `maxGroupDuration` from `moq-mux`'s nominal `sync.interval`; auto-detecting or falling back between Hang and MSF at runtime; polling for a late Hang catalog or promoting MSF to Hang mid-stream; adding fallback subscription constructors to `moq-mux`; or adding a new `unknown` section to `hang::Catalog`.

## Plan

Tracked in [moq-dev/moq#11573](https://github.com/moq-dev/moq/issues/11573) (following closed [moq-dev/moq#11211](https://github.com/moq-dev/moq/pull/11211)).

Settled decisions (2026-12-13, maintainer, `/quest-import` & `/quest-plan` of `#11573`):
- ✅ Strict catalog selection from the broadcast name suffix (`.hang` vs `.msf`, defaulting to Hang via `CatalogFormat::detect(path).unwrap_or(CatalogFormat::Hang)`) plus optional explicit override via `moq_hls::export::Config::catalog_format` and `moq export hls --catalog-format`; never subscribe to both catalogs (rejected: Hang-with-MSF fallback on un-suffixed broadcasts; polling timer loop / mid-stream promotion from `#11211`; keeping `moq-hls` Hang-only).
- ✅ Add standard `maxGroupDuration` (`draft-ietf-moq-msf-02` §5.2.26) to `moq-msf` and `@moq/msf`, deriving `sync.interval` on MSF read only (do not write `maxGroupDuration` from `moq-mux`'s nominal `sync.interval`, settled in `#11211` review).
- ✅ Keep MSF text tracks with unsupported packaging (such as `eventtimeline` captions) in `catalog.text.renditions` using `hang::catalog::Container::Unknown` (adding a `Container::unknown(kind)` constructor) and `TextFormat::Unknown(...)` when `codec` is absent (rejected: skipping with a warning; failing the whole MSF catalog; adding an opt-out flag; adding a new non-wire `unknown` section on `hang::Catalog`).

Implementation guidance:
- **`moq-msf` (`rs/moq-msf/src/lib.rs`) & `@moq/msf` (`js/msf/src/catalog.ts`)**:
  - Add `pub max_group_duration: Option<Duration>` (`#[serde(rename = "maxGroupDuration")]`) to `moq_msf::Track` (`#[non_exhaustive]`). Accept JSON numbers in milliseconds from `0` to `2^53 - 1` (finite, non-negative; reject negative/non-finite/out-of-range values as `jitter` does); serialize as whole milliseconds rounded up so the advertised maximum never understates the group duration.
  - Mirror `maxGroupDuration` on `@moq/msf`'s `TrackSchema` with matching bounds so catalogs survive decode/encode round-trips without stripping the field; update `js/msf/api/index.api.md` if the API snapshot changes.
- **`hang` (`rs/hang/src/catalog/container.rs`)**:
  - Add `Container::unknown(kind: impl Into<String>) -> Self` constructing `Container::Unknown(UnknownContainer(...))` with `{"kind": kind}` (existing `moq-ffi` conversion already filters out `Container::Unknown` renditions per the Hang spec).
- **`moq-mux` (`rs/moq-mux/src/catalog/msf/consumer.rs`)**:
  - Populate `catalog.sync.interval` on MSF read as the longest `max_group_duration` across all converted audio and video tracks when every audio and video track declares a positive (`> 0`) `max_group_duration`; leave `sync.interval` as `None` otherwise. Document that, consistent with `drafts/draft-lcurley-moq-hang.md` (`sync.interval`), the derived maximum is expected to remain fixed for a broadcast identity (a new identity is needed if the maximum changes, as changing `sync.interval` triggers existing rendition rebuild behavior).
  - For text tracks (`Role::Caption | Role::Subtitle`, or unknown role with known text codec), when `container_from_msf` returns `Ok(None)` (e.g. `eventtimeline`), construct `Container::unknown(track.packaging.to_string())` instead of failing with `Error::UnsupportedPackaging`. When `track.codec` is absent on such an unknown-container text track (e.g. `eventtimeline`, which requires `eventType` instead of `codec`), use `TextFormat::Unknown(track.packaging.to_string())`; keep returning `Error::MissingTextCodec` for supported text containers that require a codec. Keep the `Error::UnsupportedPackaging` enum variant in `0.22.x` to stay additive.
  - Confirm existing exporters ignore `TextConfig` entries with `Container::Unknown` and update `moq-mux` MSF unit tests that previously expected `Error::UnsupportedPackaging` on `eventtimeline` text tracks.
- **`moq-hls` (`rs/moq-hls/src/export/mod.rs`, `rs/moq-hls/src/server/mod.rs`) & `moq-cli` (`rs/moq-cli/src/hls.rs`, `rs/moq-cli/src/main.rs`)**:
  - Add `pub catalog_format: Option<moq_mux::catalog::CatalogFormat>` (default `None`) to `moq_hls::export::Config` (`#[non_exhaustive]`).
  - Resolve each broadcast's format strictly via `config.catalog_format.or_else(|| CatalogFormat::detect(broadcast.info().path.as_str())).unwrap_or(CatalogFormat::Hang)` in `WatchCatalog::subscribe`, `Server`'s cold-claim probe (`rs/moq-hls/src/server/mod.rs`), and included broadcasts (`include::Producer`). Never subscribe to both catalogs.
  - Wire `export.catalog_format` (`--catalog-format`) in `rs/moq-cli/src/main.rs` into `hls::export` (`moq_hls::export::Config::catalog_format` and `crate::follow::serving`'s format), matching `moq export ts` and `moq play`. Update `doc/bin/hls.md` (including that `.msf` broadcasts now strictly read the MSF catalog, so dual-catalog `moq-mux` broadcasts named `*.msf` that do not emit `maxGroupDuration` need `--catalog-format hang` or `Config::catalog_format = Some(CatalogFormat::Hang)`) and CLI tests.
- **Verification**:
  - Unit tests in `rs/moq-msf` and `js/msf` for `maxGroupDuration` parsing, bounds, rounding, and round-trip.
  - Unit tests in `rs/moq-mux` for `sync.interval` derivation (all positive -> max; missing/zero -> `None`; audio+video mix) and `eventtimeline` text tracks preserved in `catalog.text.renditions` with `Container::Unknown("eventtimeline")`.
  - Unit and server tests in `rs/moq-hls` covering `.msf` broadcasts serving HLS/DASH playlists, `.hang` and un-suffixed broadcasts subscribing only to Hang (never `catalog`), explicit `Config::catalog_format = Some(CatalogFormat::Msf)` overriding an un-suffixed broadcast name, and an MSF broadcast lacking `maxGroupDuration` producing no playlists.

Public API: additive (`moq_msf::Track::max_group_duration`, `@moq/msf` `Track.maxGroupDuration`, `hang::catalog::Container::unknown`, `moq_hls::export::Config::catalog_format`, `moq export hls --catalog-format`). Wire: additive (standard MSF `maxGroupDuration` track field per `draft-ietf-moq-msf-02` §5.2.26).

## Closes

- [#11573](https://github.com/moq-dev/moq/issues/11573)
