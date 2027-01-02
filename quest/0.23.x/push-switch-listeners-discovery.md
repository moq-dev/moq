# [M] Expose grant-filtered covering-listener discovery (Switch::listeners) on Service::MoqPush

## Goal

Expose a bounded, `Push`-grant-filtered covering-listener discovery watch (`Switch::listeners(prefix)` in `rs/moq-net` and matching `@kixel/net` / `@moq/net` push APIs over `kixel-00-wip` `Service::MoqPush`) yielding active covering listener `(prefix, identity, draining, cost)` updates and withdrawals for edge-driven HA dual-push, while keeping relay forwarding strictly N:1 anycast.

Non-goals: adding N:M relay push fan-out (explicitly excluded by `VISION.md` and [moq-publish.md](/quest/0.23/moq-publish.md)); leaking listeners outside the publisher's `Push` grant; changing wire formats or adding `(Draining, Cost)` / target-listener-identity fields to standalone `moq-lite-08-wip` edge `LISTEN`/`PUBLISH` (which [moq-publish.md](/quest/0.23/moq-publish.md) does not specify; `listeners(prefix)` + `Offer::with_listener(identity)` operate over `kixel-00-wip` `Service::MoqPush` where `CLAIM_*` already carries `(Path, Identity, Cost, Flags::Draining)`).

## Plan

Decided 2027-01-02 (afk, /quest-afk): ship an additive `0.23.x` Rust (`rs/moq-net`) and JS (`@kixel/net` / `@moq/net` over `kixel-00-wip`) listener discovery watch requiring [moq-publish.md](/quest/0.23/moq-publish.md) (which lands the unified session push APIs over [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md)) - enables edge-driven HA dual-push onto one canonical tenant prefix over `kixel-00-wip` `Service::MoqPush` with zero wire changes, without encoding replica IDs into paths or waiting on the full `kixel-net` Rattle cutover (alternatives: defer behind `kixel-net-rattle-cutover.md`, or close).

### Verified baseline on `main`

- `rs/moq-net/src/link/push/switch.rs:299-301,336-341`: `Switch::poll_listening(&self, path, was, waiter)` exposes only a boolean routability signal (`self.node.poll_routable(...)`), hiding the individual covering listener `Identity` values even though `Offer::with_listener(identity)` already accepts a target listener `Identity`.
- `rs/kixel-net/src/route/node.rs:650-670`: `Node::poll_route` returns only the best-ranked claims as `Toward` (identity and leg), while the underlying route table state already tracks all covering claims with `(Path, Identity, Cost, Draining)`.
- `drafts/draft-lcurley-kixel.md:212,680-711`: `CLAIM_START` / `CLAIM_UPDATE` / `CLAIM_END` already carry `(Path, Identity, Cost, Flags::Draining)` across the mesh, and broader covering claims are presented at each granted prefix (`Above` set) without revealing shorter ancestor prefixes.

### Implementation steps

1. **Bounded, grant-filtered listener discovery in `rs/kixel-net` (`Node`) and `rs/moq-net` (`Switch::listeners`):**
   - Add a new covering-listener read/watch on `kixel_net::route::Node` exposing all covering claims with `(Path, Identity, Cost, Draining)` (beyond `Node::poll_route`'s best-ranked `Toward`), and wrap it in an additive `Switch::listeners(prefix) -> Listeners` watch handle in `rs/moq-net` (mirroring `Origin::announced()`'s pull/poll design and bounded queue/prefix caps per `AGENTS.md`) yielding active covering listener updates and withdrawals with `(prefix, identity, draining, cost)` (using a `#[non_exhaustive]` event/entry struct).
   - **Strict `Push`-grant confinement:** Filter advertised listeners strictly by the publisher's active `Push` grant / scope so a publisher never observes listeners for non-overlapping paths outside its granted `Push` prefixes. A broader parent-prefix listener that covers a granted prefix (`Above > 0` per `drafts/draft-lcurley-kixel.md:212`) is surfaced at the granted prefix without revealing its real, shorter ancestor prefix.
   - **Bounded resources & clean terminal paths:** Bound watcher queue depth, concurrent watches, and tracked entries identically to `Origin::announced()` (`AGENTS.md`), and ensure watch drop, `Switch` close, session disconnect, and `GOAWAY` drain release all registrations and wake stranded waiters cleanly.
   - Keep `Switch::publish` / relay forwarding strictly N:1 anycast by default; callers targeting multiple HA listeners explicitly open one push per discovered `Identity` via `Offer::with_listener(identity)`.
2. **JS `kixel-00-wip` push parity (`@kixel/net` / `@moq/net`):**
   - Mirror the listener discovery API on the JS `kixel-00-wip` `Service::MoqPush` surface (building on [js-kixel-push.md](/quest/0.23/kixel-net/js-kixel-push.md) and the unified session push surface from [moq-publish.md](/quest/0.23/moq-publish.md)) so JS emitters over `kixel-00-wip` observe the exact same `(prefix, identity, draining, cost)` updates and withdrawals with matching grant filtering, bounds, and targeted `withListener(identity)` push. Standalone `moq-lite-08-wip` edge sessions without `kixel-00-wip` remain single-winner anycast (returning unsupported, never silently returning empty or pretending to target individual listeners).
3. **Verification & negative controls:**
   - Add integration tests in `rs/moq-net/tests/integration/push/` (and JS `kixel-00-wip` parity tests in `js/kixel-net` / `js/net`):
     - HA dual-push over `kixel-00-wip`: two listeners claim the same canonical prefix with distinct identities; `Switch::listeners(prefix)` reports both `(prefix, identity, draining: false, cost)`, publisher dual-pushes to both via `Offer::with_listener(id)`, and both listeners receive the pushed track.
     - `GOAWAY` / drain & failover: draining listener flips `draining: true`, then withdraws on close while a replacement listener appears; watcher emits the state transitions promptly without polling.
     - Parent-prefix covering listener under a narrower grant: two HA collectors listen at `tenants` while a publisher is granted only `push: ["tenants/42"]`; `Switch::listeners("tenants/42")` surfaces both covering listeners clamped to the granted prefix `tenants/42` without revealing the shorter ancestor prefix `tenants`, and targeted dual-push succeeds.
     - Out-of-grant negative control: a listener claiming a sibling or other non-overlapping path outside the publisher's `Push` grant (e.g. `tenants/other`) is never surfaced by `Switch::listeners(...)` (verified to fail if the grant filter is removed).
     - Cancel/drop/close teardown test verifying zero leaked watchers or stranded `kio::Waiter`s.
   - Update `js/net/api/index.api.md` / `js/kixel-net/api/index.api.md` and docs; run `just api-diff --deny --changed=origin/main`, `just rs fast kixel-net`, `just rs fast moq-net`, `just js fast net`, `just test interop --changed origin/main`, and `just ci`.

Public API: additive (covering-listener watch read on `kixel_net::route::Node` in `rs/kixel-net`, `Switch::listeners` and listener watch/event types in `rs/moq-net`, and mirrored JS `kixel-00-wip` push discovery API). Wire: none (`kixel-00-wip` `CLAIM_*` already carries `(Path, Identity, Cost, Flags::Draining)` and `Service::MoqPush` already targets a listener `Identity`).

## Required

- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip and unified Rust/JS session APIs](/quest/0.23/moq-publish.md) - establishes the unified Rust/JS session push APIs over `kixel-00-wip` (transitively requiring `js-kixel-push.md`)

## Closes

- [#15272](https://github.com/moq-dev/moq/issues/15272)

## Related

- [Push and listen from browsers over kixel-00-wip](/quest/0.23/kixel-net/js-kixel-push.md) - `@kixel/net` JS `Service::MoqPush` surface
- [Cut kixel-net over to native Rattle](/quest/0.23.x/kixel-net-rattle-cutover.md) - related `kixel-net` Rattle cutover
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - related `0.24` Rattle push graduation
