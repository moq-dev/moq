# [M] Container export ends cleanly when its broadcast closes

## Goal

A `moq-mux` container export (FLV, MKV, TS, fMP4, or MP4) whose broadcast instance closes in an orderly way returns `Ok(None)` after draining the media it already read, whichever of the track's shutdown error and the broadcast instance's close arrives first, covering renditions on the source's own broadcast, sibling renditions, and the catalog track without matching on `moq_net::Error` variants. Non-orderly failures (malformed media, protocol violations, failed transports, or tracks lost while the broadcast stays live) must still fail the export.

Non-goals: turning non-orderly transport failures into clean ends, or adding timers/timeouts to wait for a broadcast close.

## Plan

Decided 2026-12-11 (maintainer, `/quest-import` of [#11264](https://github.com/moq-dev/moq/issues/11264)): ✅ resolve clean export shutdown by checking `broadcast::Consumer::poll_closed` across the source's own broadcast, siblings, and catalog without matching on `moq_net::Error` variants, backed by a `moq-net` orderly-end / broadcast-close visibility guarantee so error-first races resolve deterministically (rejected: requiring every publisher to `finish()` tracks and leaving broadcast-close teardown as an error; closing and keeping `moq-dev/studio`'s `is_closed` workaround).

Verified current bugs in `rs/moq-mux`:
- **Own-broadcast renditions:** `ExportSource::poll_track` (`rs/moq-mux/src/container/source.rs:732, 738, 798-801`) only populates `identity` and checks `poll_closed` when `binding.sibling()` is true, so renditions on the source's own broadcast always fail the export on broadcast shutdown.
- **Error matching violation and `Unroutable` miss:** `rs/moq-mux/src/container/source.rs:790-796` matches directly on `moq_net::Error` variants (violating root `AGENTS.md`: "Never match on errors") and omits `StreamError::Unroutable` (which `a_lost_track_is_a_transport_error` returns after [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616)).
- **Catalog track:** `catalog/hang/consumer.rs` surfaces a lost catalog track as an error before any media is read, failing exporters that poll the catalog first (`container/fmp4/export.rs`, etc.).

Implementation steps:
1. **`moq-net` broadcast-close ordering / orderly-end guarantee:** Ensure that when a broadcast instance closes (locally or over the wire, honoring `rs/moq-net/AGENTS.md`'s local/remote parity rule without cascading closes across independent broadcasts/tracks), `broadcast::Consumer::poll_closed` becomes observable before (or atomically with) track loss errors triggered by that broadcast's departure, so consumers consulting `broadcast::Consumer::poll_closed` never lose an error-first race and never need to match on error variants or block on a timer.
2. **`moq-mux` shared source and catalog consumer:**
   - Track the owning `broadcast::Consumer` for both own-broadcast and sibling renditions in `ExportSource` (`rs/moq-mux/src/container/source.rs`) and in the catalog consumer (`rs/moq-mux/src/catalog/hang/consumer.rs`), so all five exporters (`flv`, `mkv`, `ts`, `fmp4`, `mp4`) inherit the fix.
   - Remove the `moq_net::Error` variant match at `rs/moq-mux/src/container/source.rs:790-796`: distinguish decode/media errors (`!consumer.lost()`) from track loss (`consumer.lost()` / pending subscription error), and treat track loss as `self.end()` when the corresponding broadcast's `poll_closed` is ready while keeping genuine non-orderly failures (`a_sibling_failure_outlives_its_instance`, malformed media, live-broadcast track refusal/drop) fatal.
   - End the export cleanly when the catalog-owning broadcast closes (stopping reads of any still-live sibling after draining buffered media).
3. **Tests:** Add whole-export tests across container exporters covering own-broadcast, sibling, and catalog shutdown in both local and remote/relay paths, verifying buffered media drains before `Ok(None)` and non-orderly failures (malformed media, unresolved/failed track on a live broadcast, failure outliving its instance) still return `Err`. Note in the PR that `moq-dev/studio`'s `is_closed` workaround (`rs/moq-studio/src/record.rs` from [moq-dev/studio#65](https://github.com/moq-dev/studio/pull/65)) can be dropped on its next `moq` bump.

Public API: none (behavior fix; additive only if `moq-net` needs an explicit non-error-matching readiness/orderly-close helper). Wire: none.

## Closes

- [#11264](https://github.com/moq-dev/moq/issues/11264)
