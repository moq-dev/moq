# [M] Unify client and relay advertise == forward symmetry in route_node and kixel_relay

## Goal

Unify client and relay `advertise == forward` symmetry across `rattle/kixel_relay`, `rattle/kixel_node`, and `rattle/route_node` (keeping shipping `rs/kixel-net` in sync via `ported.txt` parity, and extending unpublished `kixel-00-wip` in `drafts/draft-lcurley-kixel.md` with a `SETUP`-negotiated per-link claim unavailability signal so routing peers can signal local unforwardability without forging an origin's `Revision`) so one shared router/outbox invariant drives every unavailability-capable peer (all clients/edges and all negotiated routing relays) uniformly without a second shadow filter in `route_node/peers.rt`, while preserving immediate fail-fast `Unroutable` on legacy routing links that cannot carry the signal (frozen `moq-lite-07` and un-negotiated previous-release `kixel-00-wip` peers).

Non-goals:
- Proving `advertise == forward` and `decide()` waiter-wakeup completeness in cross-crate 64-bit Rattle MIR (owned by [Prove route_node advertise == forward and waiter-wakeup completeness in Rattle MIR](/quest/0.24/route-node-proofs.md), which closes [#14811](https://github.com/moq-dev/moq/issues/14811)).
- Speculatively interning/numbering `Path`, `Identity`, and `NodeName` inside `rattle/kixel_node`'s internal maps (explicitly dropped from scope by the maintainer on 2026-12-28 until a profile shows it pays).
- Narrowing `advertise == forward` to clients only (explicitly rejected by the maintainer on 2026-12-28; `VISION.md` anti-goal "No special client/relay divide").
- Modifying published wire versions (`moq-lite-01..07` or `moq-transport`) or adding wire-version branching inside `rattle/route_node` / `rattle/kixel_relay` (`AGENTS.md`).
- Blocking [track-bridge-and-reader.md](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md) or Wave 3 wire adapters (runs in parallel inside `0.23` and finishes before `0.23.0` ships).

## Plan

Settled maintainer decisions (2026-12-28, [VISION.md](/VISION.md), [#14768](https://github.com/moq-dev/moq/pull/14768), [#14837](https://github.com/moq-dev/moq/pull/14837), and [#14811](https://github.com/moq-dev/moq/issues/14811)):
- ✅ Keep `advertise == forward` uniform across clients and relays ("No special client/relay divide" in `VISION.md`) and land the runtime symmetry fix in `0.23` via one router/outbox invariant rather than a second shadow filter in `route_node/peers.rt`, while deferring cross-crate MIR proofs to `0.24` ([route-node-proofs.md](/quest/0.24/route-node-proofs.md)) and dropping unprofiled `kixel_node` map-key interning (rejected: narrowing `advertise == forward` to clients only; bolting a relay filter onto `route_node/peers.rt`; combining symmetry and heavy cross-crate MIR proofs into a single `[L]` quest blocking `0.23.0`).

### Current asymmetry and protocol constraints

- `rattle/route_node/src/peers.rt:326-328`: `RouteNode::wire` short-circuits routing peers (`if peer.routing.is_some() { return self.node.wire(peer.key); }`), bypassing `may_tell` / `is_open` (`rattle/route_node/src/peers.rt:386-389`), `doubted`, and `told` tracking.
- `rattle/route_node/src/decide.rt:75-77` and `:146-154`: `RouteNode::resolve` sets `waits = peer.routing.is_none()`, so routing peers skip the `is_held` debounce wait (`:169`) and the all-ways-refused `Severity::Refused` wait (`:250`) and receive `Answer::Unroutable(...)`.
- Between routing nodes (`Routing = 1`), `rattle/kixel_relay/src/claims.rt:236` and `routes.rt:532` forward each origin `O`'s claim set verbatim under `O`'s own `Revision` (`CLAIM_FLOOR`). Per `drafts/draft-lcurley-kixel.md:253-254`, a claim absent from a newer copy was lost and the highest `Revision` wins across all neighbours. A transit relay therefore cannot drop or suppress an individual claim inside `O`'s `CLAIM_FLOOR` batch without forging `O`'s revision or corrupting mesh-wide convergence.
- Refusal penalties (`Severity::Refused`) live only in `route_node::Penalties` (`rattle/route_node/src/penalties.rt`) and publish-grant subpath exclusions (`scope_view::Rules::{exact, excluded, hidden}`) live only in `route_node`, invisible to `kixel_relay` and `kixel_node`.
- `moq-lite-07` routing links (`rs/moq-net/src/lite/version.rs:353-363`, `rs/moq-net/src/lite/subscriber/routed.rs:353`, `wire-lite07-compat.md`) are permanent and frozen, and `rs/kixel-net/src/wire/route.rs:294` rejects unknown Route Stream message types as invalid (`drafts/draft-lcurley-kixel.md:84-86` requires any new message type or flag to be offered by both endpoints in `SETUP`, where unknown `SETUP` parameters are ignored). Simply flipping `waits = true` for routing links without the signal would stall asking relay B on `Waiting` instead of letting B fail over to relay C (`drafts/draft-lcurley-kixel.md:413`).

### Implementation plan

- **`SETUP`-negotiated per-link claim unavailability in unpublished `kixel-00-wip` (`drafts/draft-lcurley-kixel.md`, `rattle/kixel_route`, `rattle/kixel_relay`, `rattle/kixel_node`):**
  - Add a `SETUP`-negotiated per-link claim unavailability/suppression signal on the `kixel-00-wip` Route Stream (`0x3`), separate from origin `O`'s `CLAIM_FLOOR` `Revision` (per `drafts/draft-lcurley-kixel.md:84-86`, both endpoints must offer the `SETUP` parameter before sending the new message/flag; older `kixel-00-wip` peers ignore the unknown `SETUP` parameter and never receive the new Route Stream message).
  - Keep published wire versions (`moq-lite-01..07` and `moq-transport`) untouched.
  - (Rejected alternative: allowing `UNROUTABLE` as a legal transient answer for relays alone violates the 2026-12-28 maintainer decision; weakening `advertise == forward` symmetrically for both clients and relays trades away the literal invariant that `0.24/route-node-proofs.md` proves.)
- **Capability-keyed single router/outbox invariant (`rattle/kixel_relay`, `rattle/kixel_node`, `rattle/route_node`):**
  - Pass a plain boolean per-peer capability flag on `Port` / `connect()` indicating whether the peer can be told per-link claim unavailability (no wire-version knowledge or branching in `route_node` or `kixel_relay`): `true` for all edge/client peers (which already carry `ANNOUNCE_UPDATE(Unavailable)` / `ANNOUNCE_END`) and for `SETUP`-negotiated `kixel-00-wip` routing peers; `false` for frozen `moq-lite-07` routing links and un-negotiated previous-release `kixel-00-wip` routing peers.
  - Plumb temporary `Severity::Refused` exclusions and effective publish-grant serveability into `kixel_relay` / `kixel_node` so one shared reachability predicate determines both forwarding eligibility (`decide()`) and advertisement availability for every capability-enabled peer: clients receive `ANNOUNCE_UPDATE(Unavailable)` / `ANNOUNCE_END` (`stands.rt`), and negotiated routing relays receive the per-link unavailability signal (or `me` revision update / `ROUTE_END`).
  - For every peer with the unavailability capability (all clients and all negotiated routing relays), once `RouteNode::wire(peer)` drains to `None`, every live, available claim advertised to `peer` has a forwardable (`Local` / `Upstream`) or waitable (`Waiting`) answer in `RouteNode::decide()`.
  - Remove the client-vs-relay split in `rattle/route_node/src/peers.rt:326-328` and replace `waits = peer.routing.is_none()` in `rattle/route_node/src/decide.rt:153` with the plain capability check: peers WITH the unavailability capability (clients and negotiated relays alike) share one uniform path, while legacy/un-negotiated routing links WITHOUT the capability keep immediate fail-fast `Unroutable` so `0.22 <-> 0.23` and rolling upgrades never stall failover. Do **not** add a second shadow filter for routing peers in `route_node/peers.rt`; simplify `peers.rt` down to scope/grant/mount projection once the router/outbox invariant guarantees symmetry.
- **Verify multi-hop relay withdrawal and failover (crucial catch):**
  - Verify that on negotiated routing links, when relay A's only way vanishes, is outranked by a newer dead run, or is marked `Severity::Refused`, relay A signals per-link unavailability cleanly so asking relay B fails over to relay C without an 800 ms stall or two-relay mutual-wait deadlock.
  - Verify that on un-negotiated / `moq-lite-07` routing links (capability `false`), relay A keeps returning immediate `Unroutable` so asking relay B fails over immediately to relay C.
  - Cover 3-relay rings, diamond failover, mixed capable/legacy relay topologies, dead newer run outranking an older live run, `Severity::Refused` debounce, `GOAWAY`/drain, and withdrawal propagation with deterministic multi-hop tests and `klaw` exhaustive histories (`rattle/route_cases/tests/model.rs`).
- **Expand randomized & exhaustive checks (`rattle/route_cases`):**
  - Update `rattle/route_cases/src/near.rt` (`audit()`, lines 387-402, currently `if side.far.is_some() { continue; }`) to exercise both capability-enabled routing peers and legacy (capability `false`) routing peers, tracking what capability-enabled routing peers have been told as live and available (accounting for per-link unavailability) and asserting `DEAD_END` (every advertised live available claim resolves to `Local`, `Upstream`, or `Waiting` once `wire` drains to `None`) uniformly across all clients and capability-enabled routing relays.
  - Update the doc comment in `rattle/route_node/src/decide.rt:75-77` and the trust-boundary note in `rattle/README.md:124-126` once uniform symmetry holds for clients and negotiated routing relays (explicitly documenting the legacy `moq-lite-07` / un-negotiated capability-`false` fail-fast boundary, and noting that cross-crate MIR proof remains tracked in [#14811](https://github.com/moq-dev/moq/issues/14811)).
- **Maintain shipping `rs/kixel-net` parity & coordinate with `#14863`:**
  - `rs/kixel-net` remains the shipping router until a separate `rs/kixel-net` cutover retires it (`cutover-rs.md` deletes only legacy `rs/moq-net/src/{model,lite,ietf}`). `rattle/kixel_relay/ported.txt` (`rs/kixel-net/src/route/relay.rs`) and `rattle/kixel_node/ported.txt` (`rs/kixel-net/src/route/node.rs`, `rs/kixel-net/src/route/node/outbox.rs`) enforce strict Git hash parity via `just rattle` and behavioral parity via `rattle/parity` + `rs/kixel-net` `route/node/parity.rs`. Mirror every `kixel_route`/`kixel_relay`/`kixel_node` behavior and `SETUP` + Route Stream codec change into `rs/kixel-net` and update `ported.txt` hashes.
  - Coordinate with open PR [#14863](https://github.com/moq-dev/moq/pull/14863), which touches `rattle/kixel_relay/src/{router,peer,backlog,sessions,shown,stands}.rt`, `rattle/kixel_node/src/outbox.rt`, `rattle/kixel_{relay,node}/ported.txt`, and `rs/kixel-net/src/route/{relay,node/outbox}.rs`; check whether `#14863` has merged on `main` before editing those files.
- **Rattle / Snek issue filing (`AGENTS.md`):**
  - File GitHub issues on `kixel-ai/rattle` for any Rattle language, compiler, stdlib, or prover gaps hit, and on `kixel-ai/snek` for any `snek`, translation (`mir2rs`, `mir2llvm`, `snek js`), FFI, or packaging issues (include the `moq-dev/moq` crate/PR, concrete use-case, and workaround).
- **Verification:**
  - Keep `#![never_panics]` and `#![total]` across all touched Rattle crates.
  - Run `snek prove --write` on affected packaged crates (`parity`, `route_cases`, and any downstream Rattle consumer), upload updated MIR to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and verify `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust` (with `near_holds` checking clients, negotiated routing relays, and legacy routing relays, plus `klaw` multi-hop failover models), `rs/kixel-net` tests (including `route/node/parity.rs`), `just test interop --all`, mixed previous/new relay cluster rollout failover tests (covering both `moq-lite-07` fallback and un-negotiated `kixel-00-wip` peers per `AGENTS.md`), and `just ci`.

Public API: none. Wire: unpublished `kixel-00-wip` only (adds a `SETUP`-negotiated per-link claim unavailability signal on Route Stream `0x3` in `drafts/draft-lcurley-kixel.md`; published wire versions `moq-lite-01..07` and `moq-transport` unchanged; un-negotiated `kixel-00-wip` and `moq-lite-07` routing peers keep immediate fail-fast `Unroutable` for rolling-upgrade interoperability).

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Related

- [#14811](https://github.com/moq-dev/moq/issues/14811) - parent follow-up issue closed once cross-crate MIR proofs land in `quest/0.24/route-node-proofs.md`
- [Prove route_node advertise == forward and waiter-wakeup completeness in Rattle MIR](/quest/0.24/route-node-proofs.md) - `0.24` follow-up proving the unified invariant and router change-reporting contracts in 64-bit MIR
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - consumes `route_node` in `rs/moq-net`
- [Redesign moq-net and moq-lite-08 in native Rattle for 0.23](/quest/0.23/moq-net-redesign/README.md) - parent redesign epic

## Hosts

- linux - proving Rattle crates and running `snek prove --check` / `snek upload --check` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
