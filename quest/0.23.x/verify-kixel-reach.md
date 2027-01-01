# [M] Prove kixel-net CLAIM_REACH detour protocol in Rattle MIR and klaw::live

## Goal

Prove the 3-state `CLAIM_REACH` (`OPEN` / `DETOUR` / `SHUT`) per-link reachability and one-step detour routing protocol introduced by [#14893](https://github.com/moq-dev/moq/pull/14893) (`drafts/draft-lcurley-kixel.md` §"Claims without a Way", `rs/kixel-net/src/route/relay/reach.rs`, `rattle/kixel_relay/src/reach.rt`) directly at code level using **Rattle MIR specs** (`rattle/kixel_relay/specs/`) and an **exhaustive `klaw::live` `Machine`** in `rs/kixel-net/src/route/relay/tests/reach_model.rs` (driving production `Router` instances, beside `copies.rs` and `limits.rs`), keeping verification code-level per [formal-invariants/README.md](/quest/0.22.0/formal-invariants-cleanup.md) rather than adding a new standalone TLA+ model.

Non-goals: writing a new standalone `.tla` model or expanding the Weekly `tla` matrix, proving full cross-crate `route_node` `advertise == forward` or waiter-wakeup completeness (tracked in [route-node-proofs.md](/quest/0.23.x/route-node-proofs.md)), or changing the `CLAIM_REACH` wire format unless verification exposes a real protocol bug (fix inline or file a bug issue if so).

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` vision/agents audit, superseding the earlier TLA+ plan in `#14951`):
- ✅ Prove `CLAIM_REACH` directly at code level in `rattle/kixel_relay` (64-bit Rattle MIR) + a `Clone + Eq + Hash` `klaw::live` `Machine` in `rs/kixel-net/src/route/relay/tests/reach_model.rs` instead of adding a standalone TLA+ model, matching [formal-invariants/README.md](/quest/0.22.0/formal-invariants-cleanup.md) and moving toward retiring TLA+ from the toolchain (rejected: adding a new `rs/kixel-net/verify/reach/` TLA+ spec and Weekly TLC matrix leg).

### Why this matters

`#14893` added ~3,500 LOC of 3-state `CLAIM_REACH` state-machine logic across `rs/kixel-net` and `rattle/kixel_relay` without exhaustive state-space verification, and Nightly immediately caught an `Open` vs `Detour` state mismatch at `rs/kixel-net/src/route/relay/reach.rs:710` on seed `712197381`. Proving the production Rattle code directly in MIR and driving the real compiled state machine with `klaw::live` eliminates model-to-code drift and runs in `just rattle` / `just ci` on every PR instead of Weekly TLC.

### Steps

1. **Rattle MIR invariants (`rattle/kixel_relay/specs/`):**
   - Specify and prove in 64-bit Rattle MIR on `rattle/kixel_relay/src/reach.rt` (`Lead`, `Standing`, `reaches`, and one-step detour rule: a node stepping aside to a `DETOUR` neighbour reports `SHUT`):
     - `reaches` stays synchronized with `reach_for(peer, broadcast)` (`check_signal()` agreement) across every claim, route, refusal, catch-up, and epoch transition.
     - Single-hop detour invariant: no `DETOUR` standing ever forwards through another `DETOUR` peer.
   - If any proof-enabling adjustment touches `rattle/kixel_relay/src/*.rt` while `ported.txt` still tracks `rs/kixel-net`, carry the identical change into `rs/kixel-net` and refresh `ported.txt`.
2. **Exhaustive multi-relay `klaw::live` `Machine` (`rs/kixel-net/src/route/relay/tests/reach_model.rs`):**
   - Implement a `Clone + Eq + Hash` `klaw::Machine` (beside `rs/kixel-net/src/route/relay/tests/copies.rs`, rather than inside `rattle/route_cases/tests/model.rs`, whose `klaw::History` replay runs over a non-`Clone` translated `World` and cannot drive `klaw::live`). Represent the bounded 3-5 relay mesh state canonically (`Clone + Eq + Hash`, either by deriving/implementing canonical state equality on the bounded `Router` mesh + in-flight per-link `CLAIM_REACH` queues, or a faithful state projection audited with `.audit()` against production `Router` transitions; keep `rs/kixel-net` and `rattle/kixel_relay` locked via `ported.txt` parity).
   - Explore triangle, diamond, and square+chord topologies with asynchronous per-link `CLAIM_REACH` (`OPEN`, `DETOUR`, `SHUT`) delivery, local peer refusals, partial grants, link closures/reopens, and epoch transitions:
     - **No forwarding loops (`NoCycle`):** following `OPEN` and one-step `DETOUR` hops never forms a steady-state forwarding cycle.
     - **Quiescent `SettledReach`:** once external events stop and in-flight messages drain, every peer's recorded `Reach` matches the sender's actual `Standing`, and no peer holds `OPEN`/`DETOUR` to a claim that resolves `Unroutable`.
     - **Convergence under weak fairness (`ReachQuiet` & `EventuallyRouted` via `klaw::live`):** `CLAIM_REACH` updates settle in finitely many steps (no `OPEN` <-> `DETOUR` <-> `SHUT` oscillation) and every node with a live loop-free path eventually routes to it.
   - Add an explicit negative-control test (e.g., permitting a 2-step `DETOUR -> DETOUR` hop or skipping a `reaches` refresh) proving the `klaw::live` check catches the counterexample.
3. **Refresh MIR, document trust boundary, and verify:**
   - Update `rattle/README.md` (`What is proven` and the proven-vs-tested table) with the new `CLAIM_REACH` MIR invariants and `rs/kixel-net` `klaw::live` checks.
   - Run `snek prove --write` and `snek upload` (`SNEK_R2_*` from `bws`) for affected packaged crates (`parity`, `route_cases`, and downstream harnesses whose `sources.sha256` change), then verify `snek prove --check`, `snek upload --check`, `just rs fast kixel-net 'test(reach_model)'`, `just rattle`, `just rattle-rust`, and `just ci`.
   - Keep the `klaw::live` search fast enough to run in `just rs test -p kixel-net` / `just ci` on every `kixel-net` diff.

Public API: none. Wire: none.

## Role

- advice - Rattle MIR specifications in `rattle/kixel_relay` and `klaw::live` liveness modeling in `rs/kixel-net`

## Related

- [#14973](https://github.com/moq-dev/moq/pull/14973) - immediate Nightly bug fix for `#14893`
- [Prove route_node advertise == forward and waiter-wakeup completeness in Rattle MIR](/quest/0.23.x/route-node-proofs.md) - `0.24` cross-crate MIR proofs
- [Prove core implicit invariants and retire Rust TLA+ models](/quest/0.22.0/formal-invariants-cleanup.md) - code-level proof standard
- [#14893](https://github.com/moq-dev/moq/pull/14893) - PR that introduced `CLAIM_REACH`

## Hosts

- linux - proving Rattle MIR contracts with `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
