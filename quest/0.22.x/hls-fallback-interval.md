# [M] Opt-in sync.interval fallback in moq-hls

## Goal

`moq_hls::export::Config` adds an explicit opt-in fallback segment-grid duration (`fallback_interval: Option<Duration>`, defaulting to `None`) used only when a broadcast catalog omits `sync.interval`, enabling single-writer and VOD consumers to export renditions from broadcasts without a declared join interval while keeping strict multi-edge wait as the default.

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11985](https://github.com/moq-dev/moq/issues/11985)):
- ✅ Split `#11985` into two parallel quests: (1) static Hang catalogs + eager hinted `sync.interval` ([Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish](/quest/0.22.x/static-hang-catalog-interval.md)), and (2) explicit opt-in fallback `Duration` on `moq_hls::export::Config` when `sync.interval` is absent (this quest) (rejected: keeping live jitter/delay catalog republishes; closing HLS fallback; keeping current behavior).
- ✅ Opt-in fallback on `moq_hls::export::Config` takes an explicit fallback `Duration` (e.g., `fallback_interval: Option<Duration>`, default `None` keeping strict multi-edge wait) (rejected: auto-measuring from held media tracks; enum supporting both `Measure` and `Default`).
- ✅ Pin the fallback HLS segment grid for the life of a `Broadcaster` identity once fallback export starts (logging a warning if a later catalog declares a different `sync.interval`) (rejected: switching grids mid-stream via `Rendition::after`; minting a new HLS identity on grid change; settled in [moq-dev/moq#11992](https://github.com/moq-dev/moq/pull/11992#issuecomment-7737459043)).

Note on prior decision: this reverses the 2026-11-03 refusal to export without `sync.interval` in [moq-dev/moq#7652](https://github.com/moq-dev/moq/pull/7652) **only** when the caller explicitly sets `Config::fallback_interval`; default `Config::default()` behavior (`fallback_interval: None`) stays strictly unchanged so multi-edge HLS servers never diverge on segment numbering.

Verified state on `main`:
- `rs/moq-hls/src/export/mod.rs:165-184` defines `#[non_exhaustive] pub struct Config` (currently holding only `pub window: Duration`), constructed via `Config::default()`.
- `rs/moq-hls/src/export/renditions.rs:747-853` (`renditions::Producer::sync`) reads `let interval = catalog.sync.interval;`, holds media tracks subscribed in `waiting` while `interval` is `None`, and filters out all video and audio renditions until `interval.is_some()`.
- `rs/moq-hls/src/export/mod.rs:341-342` passes `config.window` into `include::Producer::new` and `renditions::Producer::new`.

Implementation guidance:
- **Public config field (`rs/moq-hls/src/export/mod.rs`)**:
  - Add `pub fallback_interval: Option<Duration>` (defaulting to `None`) to `moq_hls::export::Config` with doc comments explaining that `None` preserves strict multi-edge grid agreement (refusing to list renditions until the catalog declares `sync.interval`), while `Some(duration)` supplies a fallback grid interval for single-writer or VOD export when `catalog.sync.interval` is absent.
  - Validate or guard against `Some(Duration::ZERO)` loudly/cleanly (matching `hang::catalog::Timeline`'s positive-interval invariant in `rs/hang/src/catalog/timeline.rs:29,53`, so a zero fallback cannot divide by zero or corrupt the grid).
- **Effective interval plumbing (`rs/moq-hls/src/export/renditions.rs`, `rs/moq-hls/src/export/include.rs`, `rs/moq-hls/src/export/mod.rs`)**:
  - Compute `let effective = catalog.sync.interval.or(self.fallback_interval);` in `renditions::Producer::sync` (and propagate the effective root `sync` interval to includes if `include::Producer` forwards root `sync` while `catalog.sync.interval` is `None`).
  - When `catalog.sync.interval` is absent and `fallback_interval` is `Some(d)`: clear `waiting` holds, create and export video/audio renditions on grid `d`, and let `Broadcaster::renditions()`, `master_playlist()`, `manifest()`, and `Server` serve them normally (including `moq-archive` recordings whose archived catalog omitted `sync.interval`).
  - Once a broadcast starts exporting on `fallback_interval` (renditions created on the fallback grid), keep that selected grid fixed for the lifetime of that `Broadcaster` identity rather than switching grids mid-stream if a later catalog update declares a different `catalog.sync.interval` (log a warning instead). `Rendition::after` (`rs/moq-hls/src/export/rendition.rs:951-966`) inherits the predecessor's next segment number and discards lower numbers, so changing grids mid-stream would drop media and break RFC 8216 segment numbering for players already holding the media playlist; fixing the grid once chosen matches `hang::catalog::Timeline`'s fixed-grid invariant per broadcast identity. Idle eviction (`forget_idle` after `window + IDLE_GRACE` with zero active leases) ends that `Broadcaster` lifetime, so no active player holds the old playlist and a subsequent request starts fresh from the current catalog.
  - When `fallback_interval` is `None`, keep existing behavior bit-for-bit identical (tracks stay held in `waiting`, nothing listed until `catalog.sync.interval` arrives).
- **Verification**:
  - Add unit/integration tests in `rs/moq-hls` covering:
    - Default `Config::default()` (`fallback_interval: None`) still exports nothing when `catalog.sync.interval` is `None`.
    - `Config { fallback_interval: Some(Duration::from_secs(2)), ..Default::default() }` exports video and audio renditions and segments via both `Broadcaster::renditions()` (VOD/recorder path) and HTTP playlists/manifests when `catalog.sync.interval` is `None` (including over an archived recording without `sync.interval`).
    - Declared `catalog.sync.interval` takes precedence over `fallback_interval` when present initially; once fallback export has started, a later catalog declaring a different `sync.interval` keeps the pinned grid without dropping or renumbering already-published segments.
    - Zero `fallback_interval` is handled safely without panicking.
  - Run `just api-diff --deny` to confirm additive-only compatibility.

Public API: additive `fallback_interval: Option<Duration>` field on `#[non_exhaustive] moq_hls::export::Config`. Wire: none.

## Related

- [Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish](/quest/0.22.x/static-hang-catalog-interval.md) - sibling quest from [#11985](https://github.com/moq-dev/moq/issues/11985)

## Closes

- [#11985](https://github.com/moq-dev/moq/issues/11985)
