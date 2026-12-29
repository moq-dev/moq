# [M] Model-check kixel-net CLAIM_REACH detour protocol in TLA+

## Goal

Model-check the 3-state `CLAIM_REACH` (`OPEN` / `DETOUR` / `SHUT`) per-link reachability and one-step detour routing protocol introduced by [#14893](https://github.com/moq-dev/moq/pull/14893) (`drafts/draft-lcurley-kixel.md` §"Claims without a Way", `rs/kixel-net/src/route/relay/reach.rs`, `rattle/kixel_relay/src/reach.rt`) with TLC (`TLA+`) under `rs/kixel-net/verify/reach/`, wire it into `.github/workflows/suite-weekly.yml`'s `tla` matrix so CI runs it continuously, and verify loop freedom, detour convergence, and `check_signal()` agreement across arbitrary link closures, peer refusals, epoch upgrades, and message reorderings.

Non-goals: proving Rust or Rattle MIR code in TLA+ (MIR proofs live in [route-node-proofs.md](/quest/0.24/route-node-proofs.md)), changing the `CLAIM_REACH` wire format unless TLC exposes a real protocol bug (file an issue or fix in a follow-up if so), or rewriting `WarmSettle.tla`'s existing warm-pull model.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Keep `#14893`'s `CLAIM_REACH` protocol, fix its immediate Nightly bug in [fix-kixel-reach-anycast-and-miri.md](/quest/0/fix-kixel-reach-anycast-and-miri.md), and add a dedicated CI-wired TLA+ model check here so the 3-state `OPEN`/`DETOUR`/`SHUT` state machine has exhaustive small-mesh formal verification matching `rs/kixel-net/verify/warm/WarmSettle.tla` (rejected: reverting `#14893`; skipping TLA+ verification).

### Why this matters

`#14893` added ~3,500 LOC of 3-state `CLAIM_REACH` state-machine logic across `rs/kixel-net` and `rattle/kixel_relay` without updating `rs/kixel-net/verify/` (neither `WarmSettle.tla` nor `route-algebra`), and Nightly immediately caught an `Open` vs `Detour` state mismatch at `rs/kixel-net/src/route/relay/reach.rs:710` on seed `712197381`. Exhaustive TLC checking over 3-5 relay meshes with asynchronous per-link `CLAIM_REACH` delivery, local refusals, partial grants, and epoch transitions catches subtle oscillation, detour-cycle, and stale-signal bugs that random seed sweeps miss.

### Steps

1. **Author the TLA+ spec under `rs/kixel-net/verify/reach/`:**
   - Model a finite relay mesh (3-5 relays, triangle/diamond/square+chord topologies) with offered routes, multiple claims/epochs, local peer refusals, and asynchronous per-link `CLAIM_REACH` (`OPEN`, `DETOUR`, `SHUT`) channels alongside `CLAIM_UPDATE` / `UNROUTABLE`.
   - Mirror the rules of `drafts/draft-lcurley-kixel.md` §"Claims without a Way" and `rattle/kixel_relay/src/reach.rt` (`Lead`, `Standing`, one-step detour rule: a node stepping aside to a `DETOUR` neighbour becomes `SHUT`).
2. **Check safety and liveness properties with TLC:**
   - **No forwarding loops (`NoCycle`):** at every state, following `OPEN` and one-step `DETOUR` hops never forms a cycle, even while `CLAIM_REACH` messages are in flight (or characterize transient loop termination cleanly via hop-chain / path checks).
   - **Quiescent `advertise == forward` (`SettledReach`):** once external link/refusal/claim events stop and channels drain, every peer's recorded `Reach` matches the sender's actual `Standing`, and no peer holds `OPEN`/`DETOUR` to a claim that resolves `Unroutable`.
   - **Convergence (`ReachQuiet` & `EventuallyRouted`):** under weak fairness, `CLAIM_REACH` updates settle in finitely many steps (no `OPEN` <-> `DETOUR` <-> `SHUT` oscillation) and every node with a live loop-free path eventually routes to it.
   - Include a negative-control config (e.g., allowing a 2-step `DETOUR -> DETOUR` hop) marked with a `\* Negative control:` comment line (as `sh/tla.sh` requires so `just test tla` expects a TLC counterexample rather than reporting a failure).
3. **Wire into Weekly CI, verification docs, and `verify-*` coverage:**
   - Append a new `reach` leg (`name: reach`, `paths: rs/kixel-net/verify/reach`) at the **end** of the `tla` strategy matrix in `.github/workflows/suite-weekly.yml:357-362` (appended last per the matrix comment so existing leg cache-key indices stay stable).
   - Document the model, configs, state counts, and how to run it in `rs/kixel-net/verify/README.md`, and update the `verify-*` skill Coverage table (`.agents/skills/verify-warm/SKILL.md` or a companion `verify-reach` skill) naming `rs/kixel-net/src/route/relay/reach.rs` and `rattle/kixel_relay/src/reach.rt` so future edits know to run TLC.
   - Verify `just test tla` passes over `rs/kixel-net/verify/reach` (including confirming the negative control catches the counterexample) and `just ci` passes.
   - If TLC discovers a genuine protocol or implementation bug in `draft-lcurley-kixel.md` / `reach.rs` / `reach.rt`, either fix it cleanly with regression tests or file a concrete bug issue with the minimized TLC counterexample trace.

Public API: none. Wire: none.

## Related

- [Fix kixel-net CLAIM_REACH Open/Detour mismatch and route_cases Miri mark](/quest/0/fix-kixel-reach-anycast-and-miri.md) - immediate Nightly bug fix for `#14893`
- [Prove route_node advertise == forward and waiter-wakeup completeness in Rattle MIR](/quest/0.24/route-node-proofs.md) - `0.24` cross-crate MIR proofs
- [#14893](https://github.com/moq-dev/moq/pull/14893) - PR that introduced `CLAIM_REACH`
