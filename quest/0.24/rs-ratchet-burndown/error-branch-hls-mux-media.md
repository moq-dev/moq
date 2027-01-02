# [M] Replace error-variant control flow with typed outcomes in HLS, mux, JSON, FFI, and media crates

## Goal

Eliminate all 24 surviving `debt:` files (74 baseline hits on `origin/main` `19fc2e9e`) in `sh/rs/error-branch.allow` across `rs/moq-hls`, `rs/moq-mux`, `rs/moq-json`, `rs/moq-ffi`, `rs/moq-video`, and `rs/moq-audio`, replacing error-variant branching with typed outcomes and proving every refactor preserves denial, cache-miss, closed-track, refused-append, keyframe-skip, and hardware-fallback semantics via behavioral regression tests.

Non-goals:
- Touching retiring `rs/libmoq/src/*` (excluded per [c-retire.md](/quest/parked/c-retire.md)).
- Changing public FFI/binding ABIs (`moq-ffi`, `py/`, `cpp/`, `c/`) or breaking public Rust error types while `version.json` is in `additive` phase.
- Altering legitimate `edge:`, `api:`, or `test:` boundary mappings exempted in `sh/rs/scan.py` (except migrating remaining pure boundary mappings on mixed files out of `sh/rs/error-branch.allow` once their `debt:` branches are removed).

## Plan

Re-verify exact file paths and hit counts against `sh/rs/error-branch.allow` on `main` after `0.23` (`cutover-rs.md` updates `moq-net` callers across these crates). Follow the typed-outcome pattern in `rs/moq-hls/src/import.rs:127-180`.

### 1. `rs/moq-hls` (5 files, 31 hits)

- `rs/moq-hls/src/error.rs` (12: `status`, `is_denied`, `is_range_refused`; mixed HTTP 400/403 mapping in `rs/moq-hls/src/server/routes.rs:470,1015` and recorded-segment lookup control flow in `rs/moq-hls/src/export/rendition/vod.rs:390`), `rs/moq-hls/src/export/include.rs` (3: `Unauthorized`, `Closed`), `rs/moq-hls/src/export/rendition/media.rs` (6: `Unauthorized`), `rs/moq-hls/src/export/rendition/read.rs` (8: `Unauthorized`, `is_cache_miss`, `is_gone_publisher`), `rs/moq-hls/src/server/mod.rs` (2: `Unroutable => Resolution::Offline`).
- Return typed outcomes from export/read/scan/resolution helpers (`ScanOutcome::{Listed, RangeRefused}` so `vod.rs:390` stops calling `err.is_range_refused()`; plus typed `Closed`/`Denied`/`Offline`/`CacheMiss`/`GonePublisher` outcomes via post-`cutover-rs` `moq-net` / `moq-mux` additive public outcome methods where those crates are the upstream boundary) instead of matching `moq_net::Error` / `moq_mux::Error` variants.
- Once `vod.rs:390` stops using `is_range_refused()` for control flow, all remaining callers of `moq_hls::Error::{status,is_denied,is_range_refused}` (`routes.rs:470,1015` and `import.rs:172`) are pure HTTP `400`/`403`/status boundary conversions, so `rs/moq-hls/src/error.rs` moves under `sh/rs/scan.py`'s inline `edge` marker and drops from `sh/rs/error-branch.allow` without breaking published `moq-hls` API.
- **Regression tests:** denied broadcast/track refuses listings with HTTP 403 (never treated as a finished recording); unroutable broadcast resolves as `Resolution::Offline`; cache-miss vs gone-publisher vs unauthorized vs transient read failures behave identically; out-of-range and untimed recorded-segment lookups return HTTP 400 and end recorded-segment scans cleanly.

### 2. `rs/moq-mux` (6 files, 20 hits) and `rs/moq-json` (1 file, 4 hits)

- `rs/moq-json/src/stream/producer.rs` (4: `FrameTooLarge | DuplicateKey` vs fatal append errors at lines `183-184`, plus `Timestamp` validation).
- `rs/moq-mux/src/json.rs` (5: `Stream::append` at lines `312-315` matching `moq_json::Error::Net(FrameTooLarge | Timestamp) | DuplicateKey` across the crate boundary to tell a refused write from a dead track), `rs/moq-mux/src/container/flv/import.rs` (1: `MissingKeyframe`), `rs/moq-mux/src/container/ts/import.rs` (2: `MissingKeyframe`), `rs/moq-mux/src/container/ts/export.rs` (3: `schedule::Error::Hold | Blocked`), `rs/moq-mux/src/container/ts/follower.rs` (5: `Closed`, `retry()`, `Remote`), `rs/moq-mux/src/source.rs` (4: `Closed`, `Unauthorized`).
- Introduce additive public typed outcomes at cross-crate boundaries and internal outcomes within crates:
  - **`moq-json` -> `moq-mux`:** expose an additive public typed outcome on `moq_json::stream` (e.g. `pub enum AppendOutcome { Written(usize), Refused(Error), Ended(Error) }` returned by `pub fn Producer::try_append(&mut self, value: &T, at: moq_net::Timestamp) -> AppendOutcome`, with `Producer::append` delegating to it so the existing `Result<usize>` signature stays compatible). Update `rs/moq-mux/src/json.rs:302-325` (`Stream::append`) to match on `AppendOutcome` so neither `moq-json` nor `moq-mux` matches error variants.
  - FLV and TS importers return a typed pre-keyframe step (e.g. `ImportStep::{Written, AwaitingKeyframe}`) instead of discarding `Err(Error::MissingKeyframe(_))`.
  - TS export scheduler returns `ScheduleStep::{Ready, Hold { .. }, Blocked(_)}` instead of returning `Err(schedule::Error::{Hold, Blocked})`.
  - Track follower and `source.rs` consume typed outcomes from post-`cutover-rs` `moq-net` handles (adding additive public outcome methods on `moq-net` such as `track::Control::try_update` / follow/read outcomes where `cutover-rs.md` does not already provide them) instead of matching `moq_net::Error::Closed`, `StreamError::Unauthorized`, `Error::Remote(_)`, or `err.retry()`.
- **Regression tests:** oversized frame, duplicate key, and mismatched timestamp leave `moq-json`'s log and `moq-mux`'s catalog listing open for subsequent valid appends, while fatal write/dead-track failures close both and retire the catalog entry; pre-keyframe frames skip cleanly in FLV and TS import; TS export hold/blocked schedule pacing is unchanged; closed vs unauthorized vs transient track ends in `source.rs` and `ts/follower.rs` preserve failover/error behavior.

### 3. `rs/moq-ffi` (5 files, 8 hits)

- `rs/moq-ffi/src/auth.rs` (2: `StreamError::Cancel => MoqError::Closed`), `rs/moq-ffi/src/datagram.rs` (1: `Closed => Ok(None)`), `rs/moq-ffi/src/ffi.rs` (3: `moq_tokio::Error::Panic` and `moq_net::Error::Closed`), `rs/moq-ffi/src/join.rs` (1: `Closed`), `rs/moq-ffi/src/producer.rs` (1: `Closed => Ok(None)`).
- Replace control-flow error matching in `datagram.rs`, `join.rs`, `producer.rs`, and `ffi.rs` with typed task/driver/request completion outcomes (`Completed`, `Closed`, `Panicked`, `Failed(Error)`) backed by additive typed outcomes on the underlying `moq-net`/`moq-tokio` handles where needed; separate auth-watch loop termination from pure `MoqError` boundary mapping in `rs/moq-ffi/src/auth.rs` (moving any remaining pure `MoqError` conversion into `rs/moq-ffi/src/error.rs` or keeping it under `sh/rs/scan.py`'s inline `edge` marker so `auth.rs` drops from `sh/rs/error-branch.allow`).
- **Regression tests:** cancelled/closed auth watch exits its callback loop cleanly, closed broadcasts end datagram/producer/join loops cleanly with `None`/`Ok(())`, and a driver panic is reported exactly once without double-reporting or hanging FFI callers.

### 4. `rs/moq-video` (5 files, 9 hits) and `rs/moq-audio` (2 files, 2 hits)

- `rs/moq-video`: `decode/backend/mod.rs` (2: `UnsupportedCodec`), `decode/backend/vaapi.rs` (3: `DecodeExportedError`, `ExportError::Sync`), `encode/backend/vaapi.rs` (1: `kodecs_vaapi::Error::Refused`), `frame.rs` (2: `ScaleError::Unsupported | Transient`), `frame/vaapi.rs` (1: `kodecs_vaapi::Error::Refused`).
- `rs/moq-audio`: `decode/backend/mod.rs` (1: `Error::Unsupported`), `encode/capture.rs` (1: `moq_mux::Error::InvalidCapture` at line `673`).
- Replace internal backend-probing, VAAPI export, and scaling error matching with typed outcomes (`BackendProbe::{Ready, Unsupported(reason), Failed(err)}`, `ExportOutcome`, `ScaleOutcome::{Scaled, Unsupported, Failed(err)}`).
- **`moq-mux` -> `moq-audio`:** add an additive public method on `moq_mux::Clock` (e.g. `pub fn capture_clamped(&self, captured: Instant) -> moq_net::Timestamp` or `try_capture`) so `rs/moq-audio/src/encode/capture.rs:673` clamps out-of-range capture instants without matching `moq_mux::Error::InvalidCapture`.
- For external `kodecs_vaapi::Error::Refused` (from `moq-dev/kodecs`), if `kodecs-vaapi` has no typed outcome API on `main`, isolate that single foreign-API check at one adapter boundary under `sh/rs/scan.py`'s inline `api` marker (never duplicating it across files) and file a follow-up issue in `moq-dev/kodecs` if warranted.
- **Regression tests:** audio and video backend selection skip unsupported backends and propagate genuine init faults; frame scaling falls back to software only on `Unsupported` and propagates transient errors; audio capture clamps invalid instants identically via `moq_mux::Clock`; cross-lint platform backends cleanly.

### Verification

- `python3 sh/rs/scan.py --write` and `python3 sh/rs/scan.py` (confirming 0 remaining `debt:` rows across these 6 crates)
- `just rs fast moq-hls`, `just rs fast moq-mux`, `just rs fast moq-json`, `just rs fast moq-ffi`, `just rs fast moq-video`, `just rs fast moq-audio`, `just rs fast moq-net`
- `just test interop --changed origin/main` (required by `AGENTS.md` because `moq-ffi` and gateway `moq-hls` are modified)
- `just ci`

Public API: additive public typed outcomes on `moq-json` (`stream::AppendOutcome` / `Producer::try_append`), `moq-mux` (`Clock::capture_clamped` or `try_capture`), and any post-`cutover-rs` `moq-net` handle methods needed for `Closed`/`Denied`/`Unroutable`/`Unavailable` callers; no breaking changes or FFI ABI changes. Wire: none.

## Related

- [#15032](https://github.com/moq-dev/moq/issues/15032) - parent tracking issue (closed by the epic `README.md`)
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - updates `moq-net` callers before `0.24`
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - `rs/libmoq` is excluded and retiring
