# [S] Fix kixel-net CLAIM_REACH Open/Detour mismatch and route_cases Miri mark

## Goal

Fix the `CLAIM_REACH` state-machine bug introduced by [#14893](https://github.com/moq-dev/moq/pull/14893) where Nightly `tests / Tests (seeds)` fails `kixel-net route::tests::anycast::sweep_prefix_anycast` at `rs/kixel-net/src/route/relay/reach.rs:710` (`left: Open, right: Detour` on `MOQ_ROUTE_SEED=712197381`), carrying the exact fix into both `rs/kixel-net` and `rattle/kixel_relay` with `ported.txt` parity and refreshed MIR, and mark a third short `mesh_faults` case with `miri` in `rattle/route_cases/mir/cases.txt` so `just rattle-rust miri` passes and closes [#14926](https://github.com/moq-dev/moq/issues/14926).

Non-goals: reverting or redesigning the 3-state `CLAIM_REACH` (`OPEN`/`DETOUR`/`SHUT`) wire protocol, writing TLA+ models for `CLAIM_REACH` (tracked separately in [verify-kixel-reach-tla.md](/quest/0.23.x/verify-kixel-reach-tla.md)), or proving cross-crate `advertise == forward` MIR invariants (tracked in [route-node-proofs.md](/quest/0.24/route-node-proofs.md)).

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Fix forward `#14893`'s `reach.rs:710` bug and `#14926` Miri regression in `quest/0/` alongside a dedicated TLA+ verification follow-up in `quest/0.23.x/verify-kixel-reach-tla.md` (rejected: reverting `#14893` and re-hashing downstream Rattle MIR; fixing without a TLA+ verification follow-up).

### Evidence

- Nightly run [52552891936](https://github.com/moq-dev/moq/actions/runs/52552891936) (`tests / Tests (seeds)`, [#14947](https://github.com/moq-dev/moq/issues/14947)) failed `kixel-net route::tests::anycast::sweep_prefix_anycast`:
  - `Replay with MOQ_ROUTE_SEED=712197381 MOQ_ROUTE_CASES=1`
  - `thread 'route::tests::anycast::sweep_prefix_anycast' panicked at rs/kixel-net/src/route/relay/reach.rs:710:21: assertion left == right failed: what 3 was told of the way to (Path("pid/show/hd"), 1) of NodeName { relay: NodeId(5), marked: false }: left: Open, right: Detour`
- [#14926](https://github.com/moq-dev/moq/issues/14926): `just rattle-rust miri` fails on `main` (`thread 'mesh_faults' panicked at tests/cases/mod.rs:22:5: only 2 cases of mesh_faults`) because `#14893` added 4 `mesh_faults` entries in `rattle/route_cases/mir/cases.txt` and marked only 2 with `miri`.

### Steps

1. **Reproduce the `CLAIM_REACH` mismatch deterministically:**
   - Run `MOQ_ROUTE_SEED=712197381 MOQ_ROUTE_CASES=1 just rs fast kixel-net 'test(route::tests::anycast::sweep_prefix_anycast)'` and trace why `self.reaches` reported `Open` (implicit/unrecorded) while `self.reach_for(peer, broadcast)` computed `Detour`.
2. **Fix root cause in both `rs/kixel-net` and `rattle/kixel_relay`:**
   - Fix the missed `reaches` update / dirty-broadcast recomputation in `rs/kixel-net/src/route/relay/reach.rs` (and `relay.rs`/`raised.rs` if implicated) so `check_signal()` holds across all transitions.
   - Port the identical fix into `rattle/kixel_relay/src/reach.rt` (updating `rattle/kixel_relay/ported.txt` hashes and keeping parity with `rs/kixel-net`).
   - Add a deterministic regression test pinning seed `712197381` (or its minimized state transition) in `rs/kixel-net/src/route/relay/tests/reach.rs` and `rattle/route_cases/`.
3. **Fix `just rattle-rust miri` (`#14926`):**
   - Mark a third short `mesh_faults` case with `miri` in `rattle/route_cases/mir/cases.txt` (keeping Miri runtime fast).
4. **Refresh MIR and verify:**
   - Run `snek prove --write` and `snek upload` (`SNEK_R2_*` from `bws`) for every affected packaged harness (`parity`, `route_cases`, and any downstream harness whose `sources.sha256` changes), then verify `snek prove --check` and `snek upload --check`.
   - Verify `MOQ_ROUTE_SEED=712197381 MOQ_ROUTE_CASES=1` and a broader multi-seed `sweep_prefix_anycast` run pass, `just rattle`, `just rattle-rust`, `just rattle-rust miri` (at least `route_cases`), and `just ci` pass.

Public API: none. Wire: none.

## Closes

- [#14926](https://github.com/moq-dev/moq/issues/14926)

## Related

- [#14947](https://github.com/moq-dev/moq/issues/14947) - Nightly `tests / Tests (seeds)` failure on `sweep_prefix_anycast`
- [Model-check kixel-net CLAIM_REACH detour protocol in TLA+](/quest/0.23.x/verify-kixel-reach-tla.md) - formal model check of `OPEN`/`DETOUR`/`SHUT` convergence and signal agreement
- [Prove route_node advertise == forward and waiter-wakeup completeness in Rattle MIR](/quest/0.24/route-node-proofs.md) - `0.24` MIR proofs over `kixel_relay`, `kixel_node`, and `route_node`

## Hosts

- linux - `snek prove --check`, MIR upload, and `just rattle-rust miri` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
