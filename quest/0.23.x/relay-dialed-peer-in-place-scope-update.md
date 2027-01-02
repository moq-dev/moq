# [M] Update dialed cluster peer kixel scopes in place without redialing

## Goal

Update a dialed peer's scoped (`Routing = 0`) `dial`, `accept`, `push`, and `listen` grants in place on its live cluster link without cutting or redialing its MoQ pub/sub session, closing any tunnels, flows, or pushes no longer permitted and carrying the updated grant across future reconnects and GOAWAY handoffs.

Non-goals: adding a runtime `set_kixel_enabled(bool)` toggle on `Relay`/`Cluster` (declined because one cluster link carries both pub/sub and kixel tunnels and [lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md) enables kixel by default), changing the `kixel-00` wire format to downgrade a `Routing = 1` service in place, or avoiding redials when MoQ/origin/transport rights change or when a kixel service crosses the whole-tree (`Routing = 1 <-> 0`) boundary.

## Plan

Decided 2027-01-02 (afk, /quest-afk): decline runtime set_kixel_enabled(bool) toggle because one cluster link carries both pub/sub and kixel tunnels and lite-08-and-defaults.md enables kixel by default; instead fix the real disruption by updating dialed peers' kixel scopes in place without redialing (alternatives: implement full set_kixel_enabled toggle, or close and accept redials).

### Guidance

- **Respect `kixel-00` `Routing = 1` whole-tree boundaries (`rs/kixel-net/src/link/plane.rs:55-61, 402`, `rs/kixel-net/src/link/mod.rs:620`):**
  - When a kixel service exchanges full routes (`Routing = 1`, which requires both `claims` and `requests` to cover `""` in `Rights::whole`, e.g., an unscoped mesh peer whose `dial` and `accept` or `push` and `listen` both match `""`), shrinking its issued grant below `""` closes the whole link with `UNAUTHORIZED` per `drafts/draft-lcurley-kixel.md` ("Links between Routing Nodes").
  - Keep `Wire: none` in `0.23.x` by keeping the redial whenever any kixel service (`Stream`/`Datagram` or `MoqPush`) transitions into or out of whole-tree coverage (`whole(service)` flips between old and new resolved grants, such as narrowing an unscoped default mesh peer to `dial: []`), and updating in place whenever both old and new resolved grants stay claims-only (`Routing = 0`) for every changed kixel service.
- **Split resolved MoQ vs kixel scope comparisons (`rs/moq-relay/src/cluster/dial.rs:55, 61, 385`, `rs/moq-relay/src/cluster/peer.rs:76-103`):**
  - Today `DialTarget::same_rights` and `DialTarget::same_dial` compare `self.scope == other.scope`, so any edit to a dialed `Peer`'s `dial`, `accept`, `push`, or `listen` prefixes causes `DialEntry::switch` to cancel and redial the peer link, cutting live MoQ pub/sub and telemetry streams.
  - Compare **resolved** grants via `PeerScope::granted` rather than raw `Option<Prefixes>` fields: absent `dial`/`accept`/`push`/`listen` means "all" on an unscoped peer (`PeerScope::is_empty()`) vs "none" on a scoped peer, so an unscoped-to-scoped transition can silently change effective publish/subscribe or kixel rights if raw fields are compared.
  - Treat two targets as preserving link rights (`same_rights` / `same_dial` for keeping the running dial alive) only when:
    - every non-kixel MoQ/origin right matches (`key`, `lan`, `upstream`, resolved `root`, `mounts`, `mounts_exact` from [subscriber-exclusions-and-mount-exact.md](/quest/0.23/origin-scope/subscriber-exclusions-and-mount-exact.md), `publish`, `subscribe`, `export_exclude`, and `export_exclude_hidden`, plus `url`/`urls`/`cost`/`fingerprints`/`priority` for `same_dial`), AND
    - no kixel service crosses the whole-tree (`Routing = 1 <-> 0`) boundary.
  - Any change to `publish`/`subscribe`, `root`, `mounts`, `mounts_exact`, `export_exclude`, `export_exclude_hidden`, `upstream`, `lan`, `priority`, or whole-tree `Routing = 1` status (or removing all rights) must still redial or tear down the peer link.
- **Always attach kixel services on dialed links and propagate updates across reconnects (`rs/moq-relay/src/kixel.rs:440-455`, `rs/moq-relay/src/cluster/remote.rs:577, 606, 638, 658, 724`):**
  - Today `Kixel::dialed(&granted)` (`rs/moq-relay/src/kixel.rs:440-455`) attaches tunnel/datagram services only when `granted.tunnels()` and push only when `granted.pushes()`, and services are fixed at link setup. Always attach `tunnels`, `datagrams`, and `push` on dialed cluster links when kixel is enabled (passing empty initial grants when a service has no rights yet, matching accepted links so empty grants admit nothing and scoped none-to-some widening works in place without redialing).
  - Forward the updated resolved `auth::Grant` from the dialed peer's `PeerTarget` watch onto the running link's `kixel_net::link::Control` (`link.grant(...)`, matching accepted links in `rs/moq-relay/src/auth/refresh.rs:449` and `rs/moq-relay/src/auth/issue.rs:31`).
  - Narrowing (including clearing `dial`/`accept`/`push`/`listen` to empty on a scoped peer while MoQ pub/sub stays active) must close any active tunnels, datagram flows, or pushes no longer permitted and withdraw disallowed claims; widening must admit new tunnels, flows, or pushes without reconnect.
  - **Persist updated grants across reconnects and handoffs (`rs/moq-relay/src/cluster/remote.rs:577-724`):** Today `Dialer` builds `client.with_link(kixel.dialed(&granted))` once and reuses that client across reconnects, GOAWAY handoffs, and `live.dialer.clone()`. Ensure the dialer reads the latest resolved grant (e.g., via a shared live grant handle or rebuilt client/services on dial) so a revoked kixel scope never comes back after a peer restart, reconnect, GOAWAY handoff, or `live.dialer.clone()` replacement.
- **Verification:**
  - Add integration tests in `rs/moq-relay` covering:
    - **In-place narrow/clear/widen on a scoped peer:** keep a live MoQ pub/sub subscription and active kixel tunnel/flow/push open on a scoped dialed peer (`Routing = 0`), narrow `dial`/`accept`/`push`/`listen` (and separately clear them to empty while pub/sub stays active), assert the exact same connection ID (no redial), uninterrupted pub/sub groups, closed disallowed tunnels/flows/pushes, and in-place re-widening (including starting from empty kixel scopes on an `import`/`export`-only scoped peer and widening to `dial: ["svc"]` / `push: ["p"]`).
    - **Reconnect persistence (security negative control):** narrow a scoped peer from `dial: ["svc", "admin"]` to `dial: ["svc"]` in place, force the peer to restart/reconnect (and exercise GOAWAY handoff), and assert `admin` remains refused after reconnect.
    - **Forced-redial negative controls:** confirm that changing `import`/`export` (publish/subscribe), `root`, `mounts`, `mounts_exact`, `export_exclude`, `export_exclude_hidden`, or crossing the unscoped whole-tree (`Routing = 1`) boundary (`Peer::new(url)` -> `dial: []`) still redials cleanly (new connection ID, never closing the live link with `UNAUTHORIZED` mid-update).
  - Run `just check` and `just ci`.

Public API: none (behavior improvement on existing `moq_relay::cluster::Peer` dial updates). Wire: none.

## Required

- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - enables kixel by default on cluster links

## Closes

- [#15268](https://github.com/moq-dev/moq/issues/15268)

## Related

- [Unify Session and moq-relay live auth onto dynamic origin::Scope](/quest/0.23/origin-scope/session.md) - sibling live-scope update architecture for `moq-relay` sessions
- [Expose subscriber exclusions on Grant/Peer and add Peer::with_mount_exact](/quest/0.23/origin-scope/subscriber-exclusions-and-mount-exact.md) - adds `mounts_exact` and export exclusions to `PeerScope` that must force redials here
