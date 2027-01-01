# [M] Cut rs/kixel-net route engine over to native Rattle (kixel_relay/kixel_node) and delete legacy Rust port

## Goal

Replace the hand-written ~8k-LOC routing implementation in `rs/kixel-net/src/route/{relay.rs,relay/*,node.rs,node/outbox.rs,goaway.rs}` with the proven `#![never_panics] #![total]` native Rattle crates (`rattle/{kixel_route,kixel_relay,kixel_node}`) via `snek rs emit` / `snek rs materialize` (matching [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)), preserve `rs/kixel-net`'s public `0.23` API (`just api-diff --deny`), and delete the duplicated Rust route code and `rattle/kixel_{route,relay,node}/ported.txt` parity shackles.

Non-goals: breaking `rs/kixel-net`'s public API; porting `kixel-00` link control or `Service::MoqPush` (tracked in [rattle-kixel-push](/quest/0.24/rattle-kixel-push/README.md)); changing `WarmSettle.tla` warm-pull research specs.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ retire hand-written `rs/kixel-net/src/route/{relay,node,outbox}.rs` (~8k LOC) onto native `rattle/kixel_{relay,node}` in `0.23.x` (additive/internal swap preserving public API) so Rattle becomes single-source for `kixel-net` routing just as `cutover-rs.md` does for `moq-net` (rejected: maintaining dual Rust + Rattle route engines via `ported.txt` indefinitely).

### Steps

1. **Wire `rs/kixel-net` build & self-contained packaging:**
   - Reuse the std-only zero-`build-dep` `build.rs` pattern from [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) (`snek rs emit` in Git checkouts, `src/generated/` under `rattle_packaged` for `crates.io` tarballs and `docs.rs`).
   - Register `kixel-net` in `snek rs materialize` / `snek rs verify-package` (`rs/manual.just`, release workflow) and verify offline Nix builds.
2. **Swap `rs/kixel-net/src/route/` internals onto `rattle/kixel_{route,relay,node}`:**
   - Keep `rs/kixel-net`'s public routing types and signatures compatible (`just api-diff --deny`), delegating route/claim/outbox/goaway state directly to the generated Rattle core.
   - Delete superseded hand-written `rs/kixel-net/src/route/relay.rs` (5,547 LOC), `relay/{reach,raised,...}.rs`, `node.rs`, `node/outbox.rs`, `node/parity.rs`, and `goaway.rs` internals, plus `rattle/kixel_{route,relay,node}/ported.txt`.
3. **Preserve Kani/Agda route-algebra bindings and `klaw` coverage (zero silent proof loss):**
   - Today all 28 Kani harnesses in `rs/kixel-net/src/route/relay/proofs.rs` (run via `just rs kani kixel-net` in `.github/workflows/suite-kani.yml:18`, `rs/manual.just:101, 113`, `sh/dispatch.d/proofs.sh:38`, and `quest.toml:617`) prove `relay.rs`'s route and claim steps against the Agda algebra (`rs/kixel-net/verify/route-algebra/{Route,Claim,Increasing,Named,Sticky}.agda`), and `rs/kixel-net/src/route/tests/algebra.rs` samples `Vectors.agda` / `ClaimVectors.agda`:
     - Before deleting `rs/kixel-net/src/route/relay/proofs.rs`, verify every one of those route/claim step, rank-worsening, hop/chain-limit, floor/drain, and sticky-tie properties is proved in `rattle/kixel_relay/specs/` (extending `rattle/kixel_relay/specs/Routes.antt` + `Claim.antt` for any property not yet in MIR) AND keep `rs/kixel-net/src/route/tests/algebra.rs` generating/checking `Vectors.agda` and `ClaimVectors.agda` against the Rattle-backed `Router` (preserving `sh/dispatch.d/proofs.sh:50`'s `agda` module).
     - Once Rattle MIR covers all 28 harnesses (or any remaining Rust-wrapper-specific harnesses move onto `rs/kixel-net`'s public/generated API), remove the superseded `kixel-net` entry from `rs/manual.just`, `sh/dispatch.d/proofs.sh`, `quest.toml`, and `.github/workflows/suite-kani.yml` in the same PR (or keep only live wrapper harnesses so `just rs kani kixel-net` never runs empty).
   - Today `rs/kixel-net/src/route/relay/tests/copies.rs` (plus `limits.rs` and planned `reach_model.rs`) hashes private `Router` fields (`withdrawn`, `copies`, `sources`, `ended`, `gone`):
     - Expose a clean canonical `#[cfg(test)]` / read-only snapshot projection on `rattle/kixel_relay::Router` (emitted via `mir2rs`) so `copies.rs`, `limits.rs`, and `reach_model.rs` continue running directly over the Rattle-backed `Router` with zero deleted `klaw` tests.
   - Update `rattle/README.md` and `rs/kixel-net/README.md` to document single-source Rattle ownership and the proven-vs-tested trust boundary.
4. **Verify:** Run `snek prove --check`, `snek rs verify-package`, `just rattle`, `just rattle-rust`, `just rs fast kixel-net`, `just test route-proof` (Agda route-algebra vectors), `just api-diff --deny`, and `just ci`.

Public API: none (internal engine swap; strictly additive/compatible). Wire: none.

## Role

- advice - native Rattle cutover and `snek` packaging integration

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - establishes the `snek rs emit` / `verify-package` pattern
- [Prove kixel-net CLAIM_REACH detour protocol in Rattle MIR and klaw::live](/quest/0.23.x/verify-kixel-reach.md) - simplifies once `ported.txt` dual sync is gone
- [Prove route_node advertise == forward and waiter-wakeup completeness in Rattle MIR](/quest/0.23.x/route-node-proofs.md) - benefits from removing `rs/kixel-net` dual sync
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - builds on Rattle-native `kixel-net`

## Hosts

- linux - `snek prove --check` and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
