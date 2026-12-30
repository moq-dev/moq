# [S] Let finished tracks follow the catalog history cutoff in moq-ffi and libmoq

## Goal

Stop `rs/moq-ffi` (`Owner::keep` in `rs/moq-ffi/src/producer.rs:316`) and `rs/libmoq` (`Children::keep` in `rs/libmoq/src/publish.rs:195`) from accumulating finished catalog-tracked producers unboundedly until the broadcast closes, aligning binding producer lifetime with `moq_mux`'s catalog history retention cutoff (max age or 64 tracks, introduced in [catalog-finished-tracks.md](/quest/0.23/catalog-finished-tracks.md)).

Non-goals: exposing `end` on JSON data-track `finish` (tracked separately in [ffi-finished-track-catalog-end.md](/quest/0.23.x/ffi-finished-track-catalog-end.md)), or dropping raw / unknown-end tracks that the catalog does not retain.

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan` 24h repository audit of [#15019](https://github.com/moq-dev/moq/issues/15019)): ✅ triage `#15019` into `0.23.x` with an explicit `Maintainer:` wait because changing the documented promise that a finished producer stays servable until the broadcast closes is a behavioral contract change.

Once the `Maintainer:` choice below is settled:

- If following the catalog cutoff: stop calling `Owner::keep` / `Children::keep` for finished tracks retained by `moq_mux`'s catalog (letting the catalog's own handle keep them alive until max-age or 64-track eviction), while still parking tracks the catalog did not retain (raw tracks or unknown-end tracks); update `rs/moq-ffi`, `rs/libmoq`, and active wrapper (`py/`, `cpp/`, `c/`) docs and lifecycle tests accordingly.
- If capping parked producers by count: enforce a bounded FIFO cap (oldest first) inside `Owner::keep` and `Children::keep` with explicit tests and docs.
- Verify with `just api-diff --deny`, `just check`, `just test interop --all`, and `just ci`.

Public API: behavioral lifetime change on finished producers in `moq-ffi` and `libmoq` (gated on the `Maintainer:` decision below). Wire: none.

## Waiting

- Maintainer: How should `moq-ffi` (`Owner::keep`) and `libmoq` (`Children::keep`) bound finished producer retention now that `moq_mux` retains finished catalog tracks up to its history cutoff (max age or 64 tracks)?
  - Follow the catalog history cutoff for catalog-retained tracks, parking only uncataloged/raw/unknown-end tracks (Recommended) - eliminates unbounded per-turn producer memory growth while matching `moq_mux` catalog visibility
  - Cap parked producers by a fixed count (oldest first) independent of the catalog - bounds memory without coupling raw and catalog track lifetimes
  - Move to `0.24` breaking phase - preserves the documented `0.23` promise that every finished track stays servable until the broadcast closes

## Closes

- [#15019](https://github.com/moq-dev/moq/issues/15019)

## Related

- [A finished track stays in the hang catalog with its start and end](/quest/0.23/catalog-finished-tracks.md) - introduces catalog history retention cutoff (`max_age` or 64 tracks)
- [Pass optional end timestamp when finishing data tracks in moq-ffi and libmoq](/quest/0.23.x/ffi-finished-track-catalog-end.md) - companion additive `finish(end)` quest for JSON data tracks
