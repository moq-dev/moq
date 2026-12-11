# [M] Container export ends cleanly when its broadcast closes

## Goal

A `moq-mux` container export (FLV, MKV, TS, fMP4, or MP4) whose broadcast instance closes in an orderly way returns `Ok(None)` after draining the media it already read, whichever of the track's shutdown error and the broadcast instance's close arrives first, covering renditions on the source's own broadcast, sibling renditions, and the catalog track (Hang and MSF) without matching on `moq_net::Error` variants. Non-orderly failures (malformed media, protocol violations, upstream transport/timeout loss, or a track dropped unfinished while its broadcast stays live) must still fail the export.

Non-goals: turning non-orderly transport failures or dropped tracks into clean ends, or adding timers/timeouts to wait for a broadcast close.

## Plan

Decided 2026-12-11 (maintainer, `/quest-import` of [#11264](https://github.com/moq-dev/moq/issues/11264)): ✅ resolve clean export shutdown by distinguishing orderly broadcast close in `moq-net` without matching on `moq_net::Error` variants so own-broadcast renditions, siblings, and catalog readers end cleanly even on error-first races (rejected: requiring every publisher to `finish()` tracks and leaving broadcast-close teardown as an error; closing and keeping `moq-dev/studio`'s `is_closed` workaround).

Verified current bugs in `rs/moq-mux`:
- **Own-broadcast renditions:** `ExportSource::poll_track` (`rs/moq-mux/src/container/source.rs:732, 738, 798-801`) only populates `identity` and checks `poll_closed` when `binding.sibling()` is true, so renditions on the source's own broadcast always fail the export on broadcast shutdown.
- **Error matching violation and `Unroutable` miss:** `rs/moq-mux/src/container/source.rs:790-796` matches directly on `moq_net::Error` variants (violating root `AGENTS.md`: "Never match on errors") and omits `StreamError::Unroutable` (which `a_lost_track_is_a_transport_error` returns after [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616)).
- **Catalog track:** `rs/moq-mux/src/catalog/consumer.rs` (dispatching to `hang::Consumer` and `msf::Consumer`) propagates a lost catalog track as an error before any media is read, failing exporters that poll the catalog first.

Why polling `broadcast::Consumer::poll_closed()` or relying on `ANNOUNCE_END` alone is insufficient:
- An upstream session timeout/disconnect closes the relay's broadcast (`RouteKind::Offline` / `Lost`) and delivers `Unroutable` to active readers; treating `consumer.lost() && poll_closed()` as orderly would misreport a truncated export as `Ok(None)`.
- `a_sibling_failure_outlives_its_identity` (`rs/moq-mux/src/container/source.rs:1237-1292`, `"dropped"` case) drops a track unfinished while its broadcast is live (`Error::Dropped`) and then drops the broadcast before the next poll; checking `poll_closed()` at poll time would conflate that failure with an orderly broadcast close.
- In `lite-07`, `ANNOUNCE_END(lost=false)` reports a route withdrawal (`rs/moq-net/src/lite/announce.rs:87`, `Route::withdraw()` at `rs/moq-net/src/model/origin.rs:3630`), which can happen while the broadcast and its active tracks remain live; `withdrawn_broadcast_keeps_the_source_end` (`rs/moq-net/tests/integration/source_errors.rs:165`) exercises a withdrawal followed by an unfinished track drop and expects an error.

Implementation steps:
1. **Explicit publisher-originated orderly-end signal in `moq-net`:**
   - Distinguish a publisher-originated **orderly broadcast close** (tied directly to the broadcast/track's actual shutdown rather than a bare `ANNOUNCE_END` route withdrawal) from (a) a track dropped unfinished while its broadcast stays live (`Error::Dropped` / `StreamError::Internal`), (b) a route withdrawal followed by an unfinished track drop (`withdrawn_broadcast_keeps_the_source_end`), and (c) an abrupt transport/session failure or upstream timeout (`Lost` / `Offline`).
   - Record that outcome atomically with the track loss (e.g., an additive non-error accessor on `track::Subscriber` / `broadcast::Consumer` reporting whether the track ended due to a publisher-originated orderly broadcast close, rather than forcing callers to race two handles or match on `moq_net::Error` variants). Honor `rs/moq-net/AGENTS.md`'s local/remote parity rule so local and relayed orderly closes behave identically without turning route withdrawals or transport failures into clean ends.
2. **`moq-mux` shared source and catalog consumer:**
   - Remove the `moq_net::Error` variant match at `rs/moq-mux/src/container/source.rs:790-796` and the sibling-only `identity` special case.
   - Check the explicit orderly-close outcome in `ExportSource` (`rs/moq-mux/src/container/source.rs`) for both own-broadcast and sibling renditions, and in the shared catalog consumer (`rs/moq-mux/src/catalog/consumer.rs`, covering both Hang and MSF), so all five exporters (`flv`, `mkv`, `ts`, `fmp4`, `mp4`) inherit the fix.
   - End the export cleanly (`Ok(None)`) after draining buffered media when the catalog-owning broadcast closes orderly (stopping reads of any still-live sibling). Keep genuine non-orderly failures (malformed media, upstream timeout/disconnect, route withdrawal followed by an unfinished track drop, live-broadcast track drop, and both `"malformed"` and `"dropped"` cases of `a_sibling_failure_outlives_its_identity`) returning `Err`.
3. **Tests:** Add whole-export tests across container exporters covering own-broadcast, sibling, and catalog orderly closes (both local and remote/relay, and both Hang and MSF catalogs), verifying buffered media drains before `Ok(None)`, while an upstream session disconnect/timeout, a route withdrawal followed by an unfinished track drop (`withdrawn_broadcast_keeps_the_source_end`), and `a_sibling_failure_outlives_its_identity` (`"malformed"` and `"dropped"`) still return `Err`. Note in the PR that `moq-dev/studio`'s `is_closed` workaround (`rs/moq-studio/src/record.rs` from [moq-dev/studio#65](https://github.com/moq-dev/studio/pull/65)) can be dropped on its next `moq` bump.

Public API: additive non-error orderly-close accessor on `moq-net` if needed (no breaking change). Wire: none (uses existing track-level shutdown / clean-end signaling; does not repurpose `ANNOUNCE_END` route withdrawal as broadcast close).

## Closes

- [#11264](https://github.com/moq-dev/moq/issues/11264)
