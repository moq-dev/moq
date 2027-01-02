# [M] Add exact-path Claim flag and retryable RefuseCode::UNAVAILABLE to kixel-00

## Goal

Add exact-path claim matching (`Claim::exact` + `kixel-00` `Claim` `Flags` `0x8 = Exact` across `drafts/draft-lcurley-kixel.md`, `rs/kixel-net`, `rattle/kixel_{route,relay,node}`, Agda `route-algebra` proofs, and `@kixel/net`) and retryable `RefuseCode::UNAVAILABLE` (`0x6`) failover with 0-RTT replay before `kixel-00` freezes in `0.23.0`.

Non-goals: live transport PMTU updates on `kixel_net::datagram::Flow::max_datagram_size()` (split into [kixel-datagram-live-pmtu.md](/quest/0.23.x/kixel-datagram-live-pmtu.md) with zero wire change).

## Plan

Decided 2027-01-02 (afk, /quest-afk): add 0x8 Exact claim wire flag and RefuseCode::UNAVAILABLE (0x6) in 0.23 before kixel-00 freezes, and split live PMTU into 0.23.x with local-link clamping and zero wire change (alternatives: acceptor-local exact check without wire flag, or multi-hop in-band PMTU wire message in 0.23).

### 1. Wire specification (`drafts/draft-lcurley-kixel.md`)

- **`Claim` `Flags (8)` (`drafts/draft-lcurley-kixel.md:680-711`):**
  - Define bit `0x8 = Exact` alongside `0x1 = Unavailable`, `0x2 = Draining`, `0x4 = Marked`.
  - Specify that an `Exact` claim matches only requests whose path equals `Path` verbatim (never deeper suffixes), so suffix dials never waste a round trip to the exact acceptor and instead route to any covering non-exact subtree claim or fail with `UNROUTABLE`.
  - Define exact-vs-prefix precedence explicitly when both an exact claim and a non-exact prefix claim exist at the same path (and verify how `Above` / longest-prefix lookup treats exact claims cleanly across hops without ambiguity).
- **`RefuseCode::UNAVAILABLE` (`0x6`, `drafts/draft-lcurley-kixel.md:339, 353-360`):**
  - Add `0x6` (`UNAVAILABLE`) to `## Refusals` for a backend target being temporarily unreachable or down (distinct from `0x3` `NO_CAPACITY` local capacity exhaustion).
  - Allow a routing node that chose among tied claims to retry `REFUSE(UNAVAILABLE)` on another untried `Identity` with replayed 0-RTT bytes, under the same single-node retry, no-duplicate-`Identity`, and bounded-tries rules as `NO_CAPACITY`.

### 2. Exact-path `Claim` across Rust, Rattle, Agda, and JS

- **Public API (`rs/kixel-net/src/stream/switch.rs:584-603`, datagram claims, `js/kixel-net`):**
  - Add `Claim::exact(path)` (and `with_exact` / field as appropriate) to `kixel_net::stream::Claim` (and matching datagram/JS claim builders).
- **Route algebra, wire codec, and proofs (`rs/kixel-net/src/{route/,wire/route.rs}`, `rattle/kixel_{route,relay,node}`, `rs/kixel-net/verify/route-algebra/`, `js/kixel-net`):**
  - Carry `exact: bool` in `Claim` across `rs/kixel-net/src/route/`, `rattle/kixel_{route,relay,node}` (keeping `ported.txt` and `rattle/parity` synchronized; re-prove and upload MIR via `snek prove --write` + `snek upload`), `rs/kixel-net/src/wire/route.rs`, `js/kixel-net`, and Agda `route-algebra` + Rust Kani proofs (`rs/kixel-net/src/route/relay/proofs.rs`).
  - Coordinate carefully with [route-min-rtt-and-hops.md](/quest/0.23/path-rtt/route-min-rtt-and-hops.md) (which edits the same `Claim` wire, `rs/kixel-net/src/route/`, `rattle/kixel_*`, and `js/kixel-net` files).

### 3. Retryable `RefuseCode::UNAVAILABLE` failover (`rs/kixel-net`, `js/kixel-net`)

- Add `RefuseCode::UNAVAILABLE = Self(0x6)` in `rs/kixel-net/src/stream/mod.rs:61-75` and mirror it in `js/kixel-net`.
- Update `refuse`, `Retry::next`, and `Judge::settle` (`rs/kixel-net/src/stream/switch.rs:139, 270-279, 314-337`) so `RefuseCode::UNAVAILABLE` applies the `FULL` rank penalty (`load.refuse()`) in both retrying stream dials (`refuse`) and non-retrying stream/datagram dials (`Judge::settle`), and fails over stream dials via `Retry::next` with 0-RTT replay alongside `NO_CAPACITY`.
- When retries exhaust (or replay bytes are no longer held), settle with the actual refusing code (`UNAVAILABLE` vs `NO_CAPACITY`) rather than unconditionally replacing `UNAVAILABLE` with `NO_CAPACITY`.
- Verify `Service::Datagram` refusal propagation carries `UNAVAILABLE` cleanly and marks the refusing replica with `load.refuse()` via `Judge::settle` so subsequent datagram dials avoid the unhealthy replica.

### 4. Verification

- Prove every modified Rattle crate (`snek prove --check`, `snek upload --check`), Agda (`just test route-proof`), Kani (`just rs kani kixel-net`), and `rattle/parity`.
- Add unit and multi-hop integration tests (Rust and JS) covering:
  - exact claim accepts exact path and refuses suffix dials at the switch/relay with `UNROUTABLE` without ever delivering `Incoming` to the exact acceptor;
  - suffix dial routes to a covering non-exact prefix claim when both an exact claim and a broader claim exist, and exact-path precedence matches the spec;
  - `RefuseCode::UNAVAILABLE` fails over stream dials to a healthy replica with replayed 0-RTT bytes, penalizes the failing replica behind healthy ones (`FULL`), preserves `UNAVAILABLE` when all replicas fail with `UNAVAILABLE`, and never delivers duplicate side effects to a refusing replica;
  - after one tied replica refuses a `Service::Datagram` dial with `RefuseCode::UNAVAILABLE`, `Judge::settle` penalizes it (`load.refuse()`) so a subsequent datagram dial selects the healthy tied replica.
- Run `just check`, `just drafts check`, and `just test interop --changed origin/main`.

Public API: additive in `rs/kixel-net` and `@kixel/net` (`Claim::exact`, `RefuseCode::UNAVAILABLE`). Wire: breaking within unpublished `kixel-00-wip` (`Claim` `Flags` `0x8 = Exact`, `RefuseCode` `0x6 = UNAVAILABLE`).

## Related

- [#15269](https://github.com/moq-dev/moq/issues/15269) - closed by [kixel-datagram-live-pmtu.md](/quest/0.23.x/kixel-datagram-live-pmtu.md) once both halves land
- [Propagate non-ranking min_rtt and hops through ROUTE and CLAIM](/quest/0.23/path-rtt/route-min-rtt-and-hops.md) - edits the same `drafts/draft-lcurley-kixel.md`, `rs/kixel-net/src/route/`, `rattle/kixel_*`, and `js/kixel-net/` files
- [Cut rs/kixel-net route engine over to native Rattle (kixel_relay/kixel_node) and delete legacy Rust port](/quest/0.23.x/kixel-net-rattle-cutover.md) - retires dual Rust/Rattle route sync in `0.23.x`
- [Update kixel_net::datagram::Flow::max_datagram_size() on live local link PMTU changes](/quest/0.23.x/kixel-datagram-live-pmtu.md) - companion `0.23.x` half of `#15269`

## Hosts

- linux - `snek prove --check`, `snek upload --check`, Agda (`just test route-proof`), Kani, and interop run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
