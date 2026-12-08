# [M] Mechanize sticky next-hop settling in Agda and prove route-algebra Rust equivalence with Kani

## Goal

Close the two main semantic gaps documented in `rs/moq-net/verify/route-algebra/README.md`: mechanize the sticky next-hop settling induction in Agda (`--safe`, zero postulates, checked by Nightly `just test route-proof`) and prove with Kani (`just rs kani`) that `moq-net`'s Rust route and claim functions (`Offer::own`, `Offer::onward`, `Here::arrive`, `order`, `Claim::over`, `Claim::exported`, `Claim::adopted`, `precedence`, `claim_order`) satisfy the increasing-path-algebra axioms and match the pure algebraic specification for every bounded input, rather than relying only on the 649 sampled `refl` vectors.

Non-goals: changing the routing or claim rule, retiring the Agda proof, or modeling the surrounding router session state machine (owned by `formal-invariants/moq-net-reconnect-warm.md`).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on verification and coverage gaps):

- ✅ Carve out closing the `route-algebra` Agda-to-Rust gap into `0.22.x-later` now as strengthening an already-core proof, while leaving `moq-mux` timestamp/PCR Kani behind `formal-invariants`' closing review (rejected: gating `route-algebra` on `formal-invariants` closing; adding `moq-mux` Kani now).

Implementation guidance:

- **Agda (`rs/moq-net/verify/route-algebra/`):**
  - Mechanize the paper argument at `rs/moq-net/verify/route-algebra/README.md` ("The rule as it runs", lines 260-290): rank `R = (draining, priority, cost)` is strictly increasing across every forwarding hop, so preferring the next hop in use among equal-rank/equal-mark candidates still settles on every finite network to the same rank and mark as the fixed total order (outside the 32-hop boundary).
  - Keep every module `--safe` with zero postulates and keep `just test route-proof` within its existing Nightly budget.
  - Update `rs/moq-net/verify/route-algebra/README.md` to move sticky next-hop settling from "On paper" / "What this does not give" to "Mechanized".
- **Kani (`rs/moq-net/src/route/`):**
  - Add `#[cfg(kani)]` harnesses exercised by `just rs kani` proving:
    1. `order` and `claim_order` are strict/total orders (irreflexive, asymmetric, transitive, total over distinct keys).
    2. `Offer::onward`, `Here::arrive`, `Claim::over`, `Claim::exported`, and `Claim::adopted` are strictly increasing with respect to the algebra's rank order and never panic or overflow on boundary inputs (32-hop limit, metric saturation, session floors, named drains, marked links).
    3. Exact equivalence between the Rust functions and a clean, spec-mirroring pure reference matching `Route.agda` and `Claim.agda` (explicitly documenting any intentional boundary difference such as saturated claim cost).
  - Keep `Vectors.agda` and `ClaimVectors.agda` (`rs/moq-net/src/route/tests/algebra.rs`) as cross-tool regression guards between Rust and Agda.
  - Keep every Kani harness finishing within minutes per `rs/justfile`'s `kani` rule.

Public API: none. Wire: none.

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/m3/formal-invariants/README.md) - core formal invariants epic
- [Prove moq-net reconnect and routing invariants with kla and retire Handover TLA+](/quest/m3/formal-invariants/moq-net-reconnect-warm.md) - covers the router state machine around the algebra
