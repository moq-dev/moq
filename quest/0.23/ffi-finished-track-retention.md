# [S] Let finished tracks follow the catalog history cutoff in moq-ffi and libmoq

## Goal

Stop `rs/moq-ffi` (`Owner::keep` in `rs/moq-ffi/src/producer.rs:316`) and `rs/libmoq` (`Children::keep` in `rs/libmoq/src/publish.rs:195`) from accumulating finished catalog-tracked producers unboundedly until the broadcast closes, aligning binding producer lifetime with `moq_mux`'s catalog history retention cutoff (max age or 64 tracks, landed in [#15011](https://github.com/moq-dev/moq/pull/15011)).

Non-goals: exposing `end` on JSON data-track `finish` (tracked separately in [ffi-finished-track-catalog-end.md](/quest/0.23.x/ffi-finished-track-catalog-end.md)), dropping parked raw / unknown-end tracks that the catalog does not retain, or parking JSON snapshot and stream tracks finished without an `end`, which neither binding parks today.

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan` 24h repository audit of [#15019](https://github.com/moq-dev/moq/issues/15019)): ✅ triage `#15019` into `0.23.x` with an explicit `Maintainer:` wait because changing the documented promise that a finished producer stays servable until the broadcast closes is a behavioral contract change.

Decided 2026-12-30 (maintainer, `/quest-back`): ✅ follow the catalog history cutoff for catalog-retained tracks (parking only uncataloged/raw/unknown-end tracks) and move this quest to `0.23/` so the behavioral lifetime change ships in the open `0.23` breaking cut (rejected: keeping in additive `0.23.x`; deferring to `0.24`; capping parked producers by count).

- Stop calling `Owner::keep` / `Children::keep` for finished tracks retained by `moq_mux`'s catalog (letting the catalog's own handle keep them alive until max-age or 64-track eviction), while still parking tracks the catalog did not retain (raw tracks or unknown-end tracks); update `rs/moq-ffi`, `rs/libmoq`, and active wrapper (`py/`, `cpp/`, `c/`) docs and lifecycle tests accordingly.
- Replace the documented lifetime promise. `rs/moq-ffi/MIGRATE.md`, `rs/libmoq/MIGRATE.md`, and `py/moq-rs/MIGRATE.md` each say under "Finished tracks stay until the broadcast ends" that a finished track stays until its broadcast closes. Add a `0.22 -> 0.23` entry to each (and to `cpp/moq/MIGRATE.md` and `c/moq/MIGRATE.md`) saying which finished tracks now leave at the catalog cutoff, that their demand ends then, and which stay until the broadcast closes. Point the older sections at it, correct the same promise in `go/wrapper/MIGRATE.md`, `swift/MIGRATE.md`, and `kt/moq/MIGRATE.md` (docs only), and fix the same promise in `py/moq-rs/README.md` and the doc comments.
- Test in both `rs/moq-ffi` and `rs/libmoq`, as [#15019](https://github.com/moq-dev/moq/issues/15019) needs:
  - Late viewers: a subscriber arriving before eviction still reads a finished catalog track. After eviction its catalog entry, name reservation, and demand are gone, but a viewer that already knows the name still gets what `moq-net` serves for a track whose producer left: it drains any cached groups, or reaches the broadcast's track-request handler if one is live. A viewer already reading at eviction still drains it. A raw or unknown-end track that the bindings park today still serves a late viewer until the broadcast closes.
  - Name reuse: publishing under a finished track's name is refused while the catalog retains it, and works once it is evicted, with no parked handle still holding the name.
  - Bounded memory: finishing thousands of short tracks on one broadcast leaves at most the catalog's 64 finished tracks alive and none of them parked, counted by live producers rather than by process memory.
- Verify in the `0.23` breaking phase (`version.json` `phase = "breaking"`, which permits the lifetime change) with `just check`, `just test interop --all`, and `just ci`. No signature changes, so `just api-diff` should report no break from this quest.

Public API: breaking behavioral lifetime change on finished catalog-retained producers in `moq-ffi` and `libmoq` (evicted with the `moq_mux` catalog history cutoff instead of held until broadcast close; raw and unknown-end tracks remain parked). Wire: none.

## Closes

- [#15019](https://github.com/moq-dev/moq/issues/15019)

## Related

- [Pass optional end timestamp when finishing data tracks in moq-ffi and libmoq](/quest/0.23.x/ffi-finished-track-catalog-end.md) - companion additive `finish(end)` quest for JSON data tracks
