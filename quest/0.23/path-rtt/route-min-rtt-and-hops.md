# [M] Propagate non-ranking min_rtt and hops through ROUTE and CLAIM

## Goal

Propagate strictly non-ranking `(min_rtt, hops)` through `kixel-00-wip` `ROUTE` (`0x7`) and `CLAIM` (`CLAIM_START` / `CLAIM_UPDATE`) and `moq-lite-08-wip` `ANNOUNCE` (`Announce::Start` / `Announce::Update`) across `rattle/kixel_{route,relay,node}`, `rs/kixel-net` (including Agda route-algebra proofs and `rattle/parity`), `rattle/moq_lite08*`, `rattle/moq_host`, `js/kixel-net`, and `drafts/`, using the exact same uniform `claim + route` algebra as `Cost` so every node (client, scoped relay, and full-mesh relay) learns cumulative upstream baseline `min_rtt` and hop count with zero client/relay divide, zero timers, and zero route oscillation.

Non-goals: adding `min_rtt` or `hops` to route/claim ranking order (`Offer::rank` and `Claim::rank` stay unchanged), carrying live `srtt` in `CLAIM_UPDATE` / `ANNOUNCE_UPDATE`, modifying published `moq-lite-01..07` or `moq-transport` wire formats, or wiring public `moq-net` / `@moq/net` / `@moq/watch` APIs (owned by [expose-path-rtt-and-hops.md](/quest/0.23/path-rtt/expose-path-rtt-and-hops.md)).

## Plan

Settled in [path-rtt/README.md](/quest/0.23/path-rtt/README.md) (2026-12-31, maintainer): `(min_rtt, hops)` follows `Cost`'s exact uniform propagation across `Routing = 1` (`ROUTE` + `CLAIM`) and `Routing = 0` (collapsed into `CLAIM` / `ANNOUNCE`), stays strictly non-ranking so latency never causes route flapping, and propagates `None` whenever any hop on the path did not report `min_rtt`.

### 1. Wire specification (`drafts/draft-lcurley-kixel.md`, `drafts/draft-lcurley-moq-lite.md`)

- **`drafts/draft-lcurley-kixel.md`**:
  - `ROUTE` (`0x7`): append `Min RTT (opt(i))` (`0` = unknown, else `ms + 1`; saturates at `2^62 - 1` ms; a single-hop route to self has `Min RTT = Some(0)` = wire `1`). `ROUTE` already carries `Hop Count (1..=32)`, so no extra hop field is needed on `ROUTE`.
  - `Claim` (`CLAIM_START` / `CLAIM_UPDATE`): append `Hops (opt(i))` (`0` = unknown, else `hops + 1` with `hops <= 32`; `Some(0)` = wire `1` for origin's own local claim) and `Min RTT (opt(i))` (`0` = unknown, else `ms + 1`; `Some(0)` = wire `1` for origin's own local claim).
  - Document the uniform accounting rule:
    - Extending a `ROUTE` over a link adds the link's `min_rtt` (`Some(a) + Some(b) => Some(a.saturating_add(b))`, else `None`).
    - Combining a `Claim` with a `ROUTE` (`Claim::over`) adds `route.min_rtt` (same `Option` sum) and adds the route's physical link count `route_hops(route)` to `claim.hops` (`Some(a) + b => Some(a.saturating_add(b))`, else `None`), accounting for marked-node self-routes `[marked_node_id, own_node_id]` as `0` physical links (`min_rtt = Some(0)`).
    - Adopting a `Claim` over a `Routing = 0` link adds `1` to `claim.hops` (`Some(h) => Some(h + 1)`, `None => None`, rejecting past `MAX_HOPS`) and adds the link's `min_rtt` (`Some(a) + Some(b) => Some(a.saturating_add(b))`, else `None`).
    - **Fail-honest legacy rule (exact per version):** Only local in-process publishers (`hops = Some(0), min_rtt = Some(0)`) and protocols carrying explicit `(hops, min_rtt)` on the wire (`kixel-00-wip`, `moq-lite-08-wip`) produce `Some(...)`. Every legacy wire adapter (`moq-lite-01..06` in `rattle/moq_wire_lite06/src/discovery.rt:306`, `moq-lite-07` in `rattle/moq_wire_lite07/src/announce.rt:71`, and `moq-transport` in `rattle/moq_wire_ietf_names/src/namespaces.rt:70`) ALWAYS seeds `hops = None, min_rtt = None`, because none of them proves whether the peer is the original publisher vs a forwarding relay (e.g., plain `moq-transport` relays arrive with an empty chain and `port.is_client() == true`, and `moq-lite-06` peers may stamp their own node onto `chain`). Never guess or misreport a partial path as full-path.
  - Explicitly state that `Min RTT` and `Hops` are **informational and non-ranking**: they never enter `ROUTE` or `Claim` selection order.
- **`drafts/draft-lcurley-moq-lite.md`**:
  - Add `Hops (opt(i))` (`0` = unknown, else `hops + 1` with `hops <= 32`) and `Min RTT (opt(i))` (`0` = unknown, else `ms + 1`) to `moq-lite-08-wip` `Announce` `Claim`.

### 2. Route algebra, proofs, and Rust/Rattle parity

- **`rattle/kixel_route`, `rattle/kixel_relay`, `rattle/kixel_node`, `rs/kixel-net/src/route/`, `rs/kixel-net/verify/route-algebra/`**:
  - Add `pub min_rtt: Option<u64>` to `Offer` (`rattle/kixel_route/src/offer.rt:55`, `rs/kixel-net/src/route/relay.rs`) and `Port` (`rattle/kixel_route/src/offer.rt:165`), and `pub hops: Option<u8>` + `pub min_rtt: Option<u64>` to `Claim` (`rattle/kixel_route/src/claim.rt:43`).
  - Keep `Offer::rank()` and `Claim::rank()` / `claim_order()` 100% unchanged; update Agda route-algebra proofs (`rs/kixel-net/verify/route-algebra/{Claim,Route,Order,Vectors,ClaimVectors}.agda`) and Rattle AnTT proofs (`rattle/kixel_route/proofs/`, `rattle/kixel_relay/proofs/`) proving that `min_rtt` and `hops` are strictly non-ranking and preserve every convergence and loop-freedom theorem.
  - Verify the marked-node self-route case (`Offer::own` when `origin.marked == true` produces `[marked_node_id, own_node_id]` with `cost = 0`): marked self-routes represent 0 physical links (`min_rtt = Some(0)`, `route_hops = path.len() - usize::from(origin.marked)` or equivalent exact link count; prove exact hop count for marked and unmarked routes in tests and proofs!).
  - **Restatement gate for non-ranking route metric changes (`rattle/kixel_relay/src/routes.rt:339-377`, `rs/kixel-net/src/route/relay.rs:2817-2840`):** In `reselect(origin)`, the current gate only marks claims shown through `origin` as dirty when `flipped || remarked || moved` (where `moved` compares `Offer::rank()`). Because `min_rtt` and hop count are strictly non-ranking, `was.offer.rank() == pick.offer.rank()` would otherwise drop updates before they reach `Routing = 0` edges and scoped peers (both when a remote trunk link's `min_rtt` shifts and on an equal-cost failover to a route with a different hop count). Extend `reselect(origin)` to also detect `metrics_changed = (was.offer.min_rtt != pick.offer.min_rtt) || (route_hops(&was.offer) != route_hops(&pick.offer))` and mark every broadcast currently shown over `origin`'s route as dirty (restating `CLAIM_UPDATE` to `Routing = 0` peers without changing ranks; `Routing = 1` peers already receive the updated `ROUTE` via `self.stale.insert(origin)`).
  - Add a `Router` / `Node` method to update a live link's `Port.min_rtt` (re-emitting affected `ROUTE`s / local adopted `CLAIM`s without dropping routes or bumping ranks), and gate calls in the link driver (`rs/kixel-net/src/link/plane.rs`) with deadband hysteresis (propagate initial `min_rtt` on connect, then update only when the 60 s windowed `min_rtt` changes by >=20% and >=5 ms, rate-limited to >=5 s) so `ROUTE` / `CLAIM_UPDATE` stays quiet under normal jitter.
  - Update `rattle/kixel_route/ported.txt`, `rattle/kixel_relay/ported.txt`, `rattle/parity`, `rattle/route_node`, `rattle/route_cases`, `rattle/bridge_cases`, `rattle/lite07_cases`, `rattle/lite08_cases`, `rattle/ietf_cases`, and `rattle/moq_host` (`rattle/moq_host/src/session.rt:637`, `origin.rt`) to match cleanly.

### 3. Wire codecs (`rs/kixel-net`, `rattle/moq_lite08*`, `js/kixel-net`)

- **`rs/kixel-net/src/wire/route.rs`**: encode/decode `min_rtt` on `ROUTE` (`encode_offer` / `decode_offer`, rejecting non-zero `min_rtt` on 1-hop self-routes as `PROTOCOL_VIOLATION` matching `cost == 0`) and `(hops, min_rtt)` (`opt(i)` each) on `Claim` (`encode_claim` / `decode_claim`, rejecting `Some(h)` with `h > route::MAX_HOPS` as `PROTOCOL_VIOLATION`). Update wire unit tests and fuzzers.
- **`rs/kixel-net/src/link/plane.rs`**: read `session.metrics().min_rtt()` when constructing and refreshing `relay::Port` on all `kixel-00` services (`Stream`, `Datagram`, `MoQ`, `MoQ Push`).
- **`rattle/moq_lite08_wire/src/announce.rt` & `rattle/moq_lite08/src/claims.rt`**: add `hops: Option<u8>` and `min_rtt: Option<u64>` (`varint_opt` each) to `announce::Claim` (rejecting `Some(h)` with `h > 32`), wire through `claims.rt` (`wire_claim` / `claim`), and prove round-trip inverses in `rattle/moq_lite08_wire/proofs/Announce.antt`.
- **`js/kixel-net/src/wire.ts` & `link.ts`**: add `hops?: number` and `minRtt?: Duration` to `ClaimInfo` (`decodeInfo` / `encodeInfo`) and update `js/kixel-net/src/wire.test.ts` and `link.test.ts`.

### 4. Verification

- Prove every modified Rattle crate (`snek prove --check`, `snek upload`, `snek upload --check`) and run Miri harnesses (`just rattle-rust miri parity`, `route_cases`, `lite08_cases`, `moq_host`) plus Agda (`just test route-proof`).
- Property / multi-hop simulation tests (`rattle/route_cases`, `rs/kixel-net/src/route/tests/`):
  - Direct (`0` relays -> `hops = Some(1)`), 1-relay (`hops = Some(2)`), and 3-relay (`hops = Some(4)`, including marked upstream links) chains verify exact `min_rtt` sum and exact `hops` count.
  - **Remote trunk restatement test (negative control for `routes.rt:339-377` / `relay.rs:2817-2840`):** In `Publisher -> Ingest -> Edge -> Viewer`, shift the `Ingest <-> Edge` trunk `min_rtt` (30 ms to 90 ms) with unchanged rank AND test failover to an equal-cost route with a longer hop count; assert `Viewer` receives `CLAIM_UPDATE` carrying the updated `min_rtt` and `hops` (failing if `reselect` checks only `flipped || remarked || moved`).
  - Changing a link's `min_rtt` never changes selected route or claim rank (negative control: confirm rank invariance test fails if `min_rtt` leaks into `Offer::rank` or `Claim::rank`).
  - Legacy fail-honest test: claims entering over `moq-lite-01..06`, `moq-lite-07`, or `moq-transport` (whether direct or relayed) always propagate `hops = None, min_rtt = None`.
  - Deadband hysteresis test confirms 1-4 ms `min_rtt` noise emits zero `ROUTE`/`CLAIM_UPDATE` messages while a real >=20% & >=5 ms path shift propagates cleanly.
- Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: additive `min_rtt` and `hops` on `kixel_net::route` types (`Offer`, `Claim`, `Port`) and `@kixel/net` `ClaimInfo`. Wire: breaking within unpublished `kixel-00-wip` (`ROUTE` appends `Min RTT`, `Claim` appends `Hops` + `Min RTT`) and `moq-lite-08-wip` (`Announce` `Claim` appends `Hops` + `Min RTT`); published `moq-lite-01..07` and `moq-transport` unchanged.

## Required

- [Expose min_rtt across transports and link-scoped PROBE](/quest/0.23/path-rtt/transport-min-rtt.md) - supplies `Metrics::min_rtt()` for `kixel-00` link ports

## Related

- [#15136](https://github.com/moq-dev/moq/issues/15136) - core `ROUTE` + `CLAIM` propagation layer
- [Add moq-lite-08, kixel-00, and moq-transport sessions to rattle/moq_host](/quest/0.23/moq-net-redesign/moq-host-protocols.md) - touches `rattle/moq_host` session/origin wiring

## Hosts

- linux - `snek prove --check`, `snek upload --check`, Miri, Agda (`just test route-proof`), and `just test interop --all`
- x86_64
- aarch64
