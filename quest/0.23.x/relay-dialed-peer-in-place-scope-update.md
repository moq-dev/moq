# [M] Update dialed cluster peer kixel scopes in place without redialing

## Goal

Update a dialed peer's `dial`, `accept`, `push`, and `listen` scopes in place on its live cluster link without cutting or redialing its MoQ pub/sub session, closing any tunnels, flows, or pushes no longer permitted.

Non-goals: adding a runtime `set_kixel_enabled(bool)` toggle on `Relay`/`Cluster` (declined because one cluster link carries both pub/sub and kixel tunnels and [lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md) enables kixel by default), or keeping a dialed link alive when publish/subscribe/root/mount/upstream/lan/priority rights change.

## Plan

Decided 2027-01-02 (afk, /quest-afk): decline runtime set_kixel_enabled(bool) toggle because one cluster link carries both pub/sub and kixel tunnels and lite-08-and-defaults.md enables kixel by default; instead fix the real disruption by updating dialed peers' kixel scopes in place without redialing (alternatives: implement full set_kixel_enabled toggle, or close and accept redials).

### Guidance

- **Split resolved MoQ vs kixel scope comparisons (`rs/moq-relay/src/cluster/dial.rs:55, 61, 385`, `rs/moq-relay/src/cluster/peer.rs`):**
  - Today `DialTarget::same_rights` and `DialTarget::same_dial` compare `self.scope == other.scope`, so any edit to a dialed `Peer`'s `dial`, `accept`, `push`, or `listen` prefixes causes `DialEntry::switch` to cancel and redial the peer link, cutting live MoQ pub/sub and telemetry streams.
  - Compare **resolved** grants via `PeerScope::granted` (`rs/moq-relay/src/cluster/peer.rs:76-103`) rather than raw `Option<Prefixes>` fields: absent `dial`/`accept`/`push`/`listen` means "all" on an unscoped peer (`PeerScope::is_empty()`) vs "none" on a scoped peer, so an unscoped-to-scoped transition can silently change effective publish/subscribe or kixel rights if raw fields are compared.
  - Treat two targets as preserving link rights (`same_rights` / `same_dial` for keeping the running dial alive) when their non-kixel transport and MoQ rights match (`key`, `lan`, `upstream`, resolved `root`, `mounts`, `publish`, `subscribe`, plus `url`/`urls`/`cost`/`fingerprints`/`priority` for `same_dial`), even if resolved `dial`, `accept`, `push`, or `listen` changed.
  - Any change to publish/subscribe/root/mounts/upstream/lan/priority (or removing all rights) must still redial or tear down the peer link.
- **Apply kixel scope updates in place on the live dialed link:**
  - Accepted links already update in place via `authorize` (`rs/moq-relay/src/auth/refresh.rs:449`, `rs/moq-relay/src/auth/issue.rs:31` calling `link.grant(...)`).
  - Forward the updated resolved `auth::Grant` from the dialed peer's `PeerTarget` watch onto the running link's `kixel_net::link::Control` (`link.grant(...)`) whenever only the kixel scopes change on an active link.
  - Narrowing (including clearing `dial`/`accept`/`push`/`listen` to empty while MoQ pub/sub stays active) must close any active tunnels, datagram flows, or pushes no longer permitted and withdraw disallowed claims; widening must admit new tunnels, flows, or pushes without reconnect.
- **Verification:**
  - Add an integration test in `rs/moq-relay` that keeps a live MoQ pub/sub subscription and an active kixel tunnel (plus flow/push coverage) open over a dialed cluster peer, updates the peer configuration to narrow (and separately clear) `dial`/`accept`/`push`/`listen`, and asserts:
    - the dialed session keeps the exact same connection ID (no redial),
    - pub/sub groups continue flowing uninterrupted,
    - disallowed tunnels/flows/pushes close promptly while permitted ones remain open, and
    - re-widening admits new tunnels/flows/pushes on the same link.
  - Add a negative-control test confirming that changing `import`/`export` (publish/subscribe) or `root`/`mounts` still redials (new connection ID), and that transitioning between unscoped (`PeerScope::default()`) and explicitly scoped `Peer` compares resolved grants accurately.
  - Run `just check` and `just ci`.

Public API: none (behavior improvement on existing `moq_relay::cluster::Peer` dial updates). Wire: none.

## Required

- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - enables kixel by default on cluster links

## Closes

- [#15268](https://github.com/moq-dev/moq/issues/15268)

## Related

- [Unify Session and moq-relay live auth onto dynamic origin::Scope](/quest/0.23/origin-scope/session.md) - sibling live-scope update architecture for `moq-relay` sessions
- [Expose subscriber exclusions on Grant/Peer and add Peer::with_mount_exact](/quest/0.23/origin-scope/subscriber-exclusions-and-mount-exact.md) - sibling `moq-relay` `PeerScope` changes
