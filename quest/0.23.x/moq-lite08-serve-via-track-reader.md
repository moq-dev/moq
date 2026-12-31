# [M] Deduplicate moq_lite08::Serve onto track_reader::TrackReader

## Goal

Refactor `rattle/moq_lite08/src/serve.rt` (2,416 LOC) to delegate range/boundary coordination, `live_threshold`, `historical_live`, `open_intact`, `max_delay` expiration, `STOP_GRACE` deadlines, and ledger accounting to `rattle/track_reader::TrackReader` (extending `TrackReader` cleanly where `moq-lite-08` needs unified streaming hooks such as `Mode::Info` or open-group live/past interleaving), deleting the duplicated range/cache/live-ring orchestration in `serve.rt`.

Non-goals: changing `moq-lite-08` wire framing or semantics; splitting other Rattle monolith modules (tracked in [rattle-split-monolith-modules.md](/quest/0.23.x/rattle-split-monolith-modules.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ deduplicate `rattle/moq_lite08/src/serve.rt` onto `rattle/track_reader::TrackReader` in `0.23.x` so `moq-lite-08` inherits `TrackReader`'s proved `Ledger`/`Meets`/`Through`/`AtEnd` invariants and cannot drift on `is_expired`, `max_delay`, or `deadline()` (rejected: keeping two independent `Past` + `LiveReader` orchestrators in `track_reader` and `moq_lite08`).

### Steps

1. **Audit exact feature delta between `moq_lite08::Serve` and `track_reader::TrackReader`:**
   - Identify every capability `moq_lite08::Serve` currently open-codes over `Past` + `LiveReader` (`Mode::Info`, `LiveBack` + `Max Delay` historical exemption, `STOP_GRACE` future-bound settlement, `open_intact` streaming, `SUBSCRIBE_DROP(Permanent|Retryable)` emission, `deadline()`).
   - Add clean, minimal hooks to `rattle/track_reader` so `TrackReader` serves both `moq_wire_lite`/`moq_wire_ietf` and `moq_lite08` uniformly without wire-version conditionals.
2. **Rewrite `rattle/moq_lite08/src/serve.rt` as a thin wire adapter over `TrackReader`:**
   - Keep stream-credit accounting, uni `GROUP` stream framing, `Pass` permit gating, and `SUBSCRIBE_OK`/`SUBSCRIBE_DROP` encoding in `moq_lite08`, while delegating group selection, expiration, and completion boundaries to `TrackReader`.
   - Delete the duplicated `is_expired`, boundary, and `Past`/`LiveReader` handoff logic from `serve.rt`.
3. **Verify & refresh MIR:**
   - Ensure all `rattle/lite08_cases`, `rattle/bridge_cases`, `rattle/lite07_cases`, `rattle/ietf_cases`, and `rattle/moq_host` tests and `klaw` schedules stay green.
   - Run `snek prove --write` + `snek upload` for affected packaged crates, then `just rattle`, `just rattle-rust`, and `just check`.

Public API: none. Wire: none.

## Role

- advice - Rattle core refactoring and MIR proof maintenance

## Related

- [Fix Rattle protocol deadlines, bounds, route settle, Origin IDs, and StreamSlab leaks](/quest/0.23/moq-net-redesign/rattle-protocol-bounds-and-liveness.md) - immediate `0.23` fixes for `moq_lite08::Serve` before cutover
- [Split oversized Rattle .rt modules into focused submodules](/quest/0.23.x/rattle-split-monolith-modules.md) - sibling Rattle modularity work
- [Prove moq_lite08 span accounting, stream credit, liveness, and host bounds in Rattle MIR](/quest/0.23.x/rattle-moq-lite08-proofs.md) - becomes much smaller and cleaner once `Serve` reuses `TrackReader`

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
