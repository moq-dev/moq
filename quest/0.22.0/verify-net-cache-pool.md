# [L] Prove moq-net cache pool accounting and eviction invariants with Verus and klaw

## Goal

`rs/moq-net/src/model/cache.rs` (the shared byte-budget `Pool`, `Charge`, eviction debt accrual, mean last-access-time frontier, idle expiry, pins, floors, and per-session `live_edges` budgets) has its unbounded arithmetic proved with Verus (`just rs verify` via `rs/moq-net/verify-verus/`) and its concurrent lifecycle invariants exhaustively checked with `klaw` in `cargo nextest`, fixing small non-breaking root causes inline and filing reproducible follow-up issues for larger counterexamples.

Non-goals: duplicating `moq-relay`'s cache-budget wrapper proof (covered by relay-and-auth / [moq-dev/moq#11621](https://github.com/moq-dev/moq/pull/11621)), adding standalone `.tla` specs, or changing `moq-net` public API or wire behavior.

## Plan

Done so far: the bounded Verus slice for `Pool::accrue` multiplication, division, and saturation is complete. The remaining charge-conservation, the `used <= target` guard, the `reclaimable()` cap, carried-debt, access-mean, and production-backed KLA lifecycle work stays open for a follow-up iteration on this quest.

Decided 2026-12-15 (maintainer, `/quest-plan` on core formal proofs):
- ✅ Prove `moq-net`'s `cache.rs` using Verus for unbounded accounting/debt/mean-frontier arithmetic and `klaw` for write/evict/pin/floor/resize/expiry lifecycles, running as a standalone core verification quest in `0.22.0` (rejected: leaving `cache.rs` outside formal verification; blocking on `formal-invariants`' closing review).

Implementation guidance:

- Coordinate with [routed-track-typed-backend](https://github.com/moq-dev/moq/pull/11929) if it has merged before starting; target the current `cache.rs` implementation directly without adding drift-prone mirrors.
- **Verus (`rs/moq-net/verify-verus/`, run by `just rs verify`):**
  - Extract/annotate the pure accounting and debt-accrual arithmetic in `rs/moq-net/src/model/cache.rs` (and `rs/moq-net/src/model/track/state.rs`'s debt cap/payment math) using `#[cfg_attr(verus_keep_ghost, verus_spec(...))]` (no `vstd` in normal builds) and prove:
    1. **Sequential / quiescent charge conservation:** Unsigned pool totals (`used`, `recorded`) never underflow, and in any quiescent state (after all concurrent footprint updates complete) `used`, `pinned`, `pins`, `floating`, `fill_held`, and per-session `live_edges` (`EdgesInner::used`) reconcile to the exact sum of active charges (preserving the intentional `AtomicI64` signedness in `cache.rs:219-237, 1029-1032` where transient footprint flips may dip those signed counters below zero under concurrency).
    2. **Bounded eviction debt (`Pool::accrue` and `track/state.rs` debt cap):** `Pool::accrue` saturates safely without wrapping, returns `None` when `used <= target` (including when capacity is below pinned bytes so un-reclaimable pins never accrue infinite debt), and `track/state.rs`'s carried debt stays bounded by the pool-wide `Pool::reclaimable()` value sampled when debt accrues (`cache.rs:468-469`, `track/state.rs:3467-3472`) rather than requiring every small write to reduce excess immediately (preserving carried-debt deferral for oversized victims as tested by `small_writes_carry_debt`).
    3. **Coherent-snapshot access mean (`Pool::average`, `access_insert`, `access_remove`, `access_refresh`):** Under the documented `TICK_MS = 100` horizon/group-count bounds (`cache.rs:105-113`), coherent snapshots of `(access_sum, access_count)` never overflow or divide by zero and keep `access_sum / access_count` within `[min_access, max_access]`, while accepting that concurrent `Relaxed` reads in `Pool::average` (`cache.rs:866-875`) are intentionally approximate.
- **`klaw` (`cargo nextest`, fast enough for `just ci`):**
  - Exhaustively explore bounded schedules of multi-track writes, reads (clearing/updating access timestamps), `Pool::poll` idle expiry, `Pool::resize` shrinks, `Pin` acquire/release, `Link::Local` floor protection, session `live_edges` shedding (priority order, never shedding another session's live edge), track finishes, and group drops/aborts:
    - `LiveEdgeProtected`: byte-pressure eviction never evicts a live track's latest group (except when its own session's `live_edges` budget sheds it in priority order).
    - `NoLeakedCharges`: once all group, pin, and track handles drop (remembering that finishing a track can leave cached groups alive for remaining readers), those released owners contribute zero bytes to `used`, `pinned`, eviction debt, and session `live_edges`, accounting separately for pool-owned spare encoders (`SPARE_ENCODERS * flate::ENCODER_HEAP`, as tested in `rs/moq-net/src/model/cache/test.rs:50-52`).
    - `EvictionProgressAndFrontier`: repeated over-capacity writes accumulate enough debt to retire an eligible evictable victim once payable, and write-time eviction respects the sampled `Pool::average` frontier (never evicting a group accessed strictly more recently than the frontier value read by that eviction pass).
    - `ExpiryFreesEndedTracks`: after a track ends, stalled pins/consumers cannot keep its bytes alive past idle expiry (`Pool::poll`).
  - Assert `find` witness reachability for every rule (carried-debt deferral followed by victim eviction, pin-over-capacity, resize shrink, floor release before live-edge shed, cross-session isolation, idle expiry, spare encoder retention) and verify broken-variant mutants fail both Verus and `klaw`.

Public API: none. Wire: none.

## Related

- [Separate routed and cached tracks at creation](https://github.com/moq-dev/moq/pull/11929) - refactors `cache.rs` alongside routed/cached track separation
- [Prove core implicit invariants and retire Rust TLA+ models](/quest/0.22.0/formal-invariants/README.md) - sibling core formal verification epic
