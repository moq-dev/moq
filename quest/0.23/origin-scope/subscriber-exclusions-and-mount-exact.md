# [M] Expose subscriber exclusions on Grant/Peer and add Peer::with_mount_exact

## Goal

Allow a `moq-auth` grant or `moq-relay` cluster `Peer` to exclude hidden or named prefixes from subscribers (in both discovery and explicit requests) and mount one exact path (`Peer::with_mount_exact`), mirrored in `js/auth` and gated for older relays.

Non-goals: replacing declarative `origin::View` or dynamic `origin::Scope` (owned by [model.md](/quest/0.23/origin-scope/model.md) and [session.md](/quest/0.23/origin-scope/session.md)), or changing `Grant.publish.exclude_hidden` semantics.

## Plan

Decided 2027-01-02 (afk, /quest-afk): plan subscriber exclude/exclude_hidden on Grant/Peer (breaking Grant.subscribe type in 0.23 beside origin-scope/model.md, mirrored in js/auth) plus Peer::with_mount_exact (alternatives: additive-only wrapper in 0.23.x, or close and keep hidden paths readable by exact name).

### 1. Auth grant model and wire format (`rs/moq-auth`, `js/auth`)

- **Break `Grant.subscribe` in `0.23` (`rs/moq-auth/src/grant.rs`, `rs/moq-auth/src/wire.rs`, `js/auth/`):**
  - Extend `Grant.subscribe` (currently `Access`) to carry `exclude: Prefixes` and `exclude_hidden: Prefixes` alongside `path` and `rate`, using the same compact JSON wire representation as `Grant.publish` (bare array when uncapped and with no exclusions; object `{"path": [...], "rate": ..., "exclude": [...], "exclude_hidden": [...]}` with each optional field omitted when absent/empty). Keep JWT token claims plain `Access`.
  - Mirror schema, serialization, validation, and contract tests in `js/auth` (`AGENTS.md` Cross-Package Sync), updating the existing negative tests at `rs/moq-auth/src/grant.rs:554` and `js/auth/src/contract.test.ts:282` that currently reject `subscribe.exclude_hidden` while continuing to reject malformed inputs (`null`, wildcards, empty redundant objects).
  - **Older-relay wire gating:** Document and test that auth servers emit `subscribe.exclude` / `subscribe.exclude_hidden` only when `Request::relay` names a `0.23+` relay; pre-`0.23` relays reject unknown object fields on `subscribe`, failing closed rather than silently widening access.

### 2. Relay `Peer` API and origin wiring (`rs/moq-relay`)

- **Cluster `Peer` API (`rs/moq-relay/src/cluster/peer.rs`, `rs/moq-relay/src/cluster/dial.rs:889-915`):**
  - Add `Peer::with_mount_exact(at, target)` (plus getter and `PeerObject` serde support) and export-side subscriber exclusions (`Peer::with_export_exclude`, `Peer::with_export_exclude_hidden`, plus getters and serde fields) so outbound dialed peers isolate hidden/excluded subtrees (such as `<uplink_root>/.kixel/node/<id>`) symmetrically with accepted clients and accepted peers, addressing `rs/moq-relay/src/cluster/dial.rs:907-913` where dialed links export with hidden routes enabled.
- **Origin scoping & precedence (`rs/moq-relay/src/cluster.rs:399, 408`, `rs/moq-relay/src/cluster/admit.rs:298`, `rattle/scope_view/src/scope.rt`):**
  - Wire subscriber exclusions and exact mounts at the actual origin-construction seam in `Cluster::subscriber` / `Cluster::publisher` (`rs/moq-relay/src/cluster.rs:399, 408`) and `Cluster::mounted` (`rs/moq-relay/src/cluster/admit.rs:298`), NOT only `admit.rs`.
  - Note that legacy `Producer::exclude_hidden` (`rs/moq-net/src/model/origin/producer.rs:807`, `rs/moq-net/src/model/origin/scope.rs:1005`) leaves reads unaffected and cannot be reused directly; apply subscriber exclusions through [model.md](/quest/0.23/origin-scope/model.md)'s `origin::View` backed by `rattle/scope_view/src/scope.rt` (`Rules` already models `exact`, `excluded`, `hidden_excluded`, and `hidden`) so both `announced()` discovery AND explicit `request()` fail closed with `StreamError::Unauthorized` on any excluded prefix or `.`-prefixed segment at any depth beneath an `exclude_hidden` prefix.
  - **Application order and deny-over-allow precedence:** Apply exclusions and mounts monotonically so a mount (prefix or exact) whose target overlaps an exclusion is refused rather than silently reopening an excluded subtree, and `mount_exact` (`rs/moq-net/src/model/origin/producer.rs:850` / `origin::View`) exposes only exact `at -> target` read-only while rejecting `at/child` with `StreamError::Unauthorized` and disallowing publish beneath `at`.
  - Ensure live lease re-checks (`rs/moq-relay/src/auth/refresh.rs:434`) enforce subscriber exclusion changes fail-closed (either updating monotonically in place over dynamic `origin::Scope` or closing the session if immutable).

### 3. Verification

- Rust and JS contract tests (`rs/moq-auth`, `js/auth`) for `Grant.subscribe` `exclude` / `exclude_hidden` round-trips, validation rejections, and older-relay gating.
- `moq-relay` authorization integration tests (negative controls that fail without the enforcement):
  - wildcard JWT (`subscribe: [""]`) and all-prefix mTLS peers (both accepted and outbound dialed) cannot discover OR explicitly `request()` `<root>/.kixel/node/<id>` or nested hidden/excluded paths;
  - cluster-forwarded requests cannot bypass exclusions;
  - `Peer::with_mount_exact` exposes the exact mounted broadcast read-only while rejecting sibling/child paths (`at/rest`) with `StreamError::Unauthorized`, and refuses mounts whose target overlaps an exclusion.
- Mark the PR title `!` and document the `Grant.subscribe` type break in PR `## Impact` / `MIGRATE.md`. Run `just check` and `just ci`.

Public API: breaking in `moq-auth` (`Grant.subscribe` gains `exclude` and `exclude_hidden`), mirrored in `@moq/auth`; additive in `moq-relay::cluster::Peer` (`with_mount_exact`, export exclusions). Wire: additive/gated JSON fields on `Grant.subscribe` (emitted only when `Request::relay` names a `0.23+` relay; pre-`0.23` relays fail closed).

## Required

- [Dynamic revocable origin::Scope in moq-net and @moq/net model](/quest/0.23/origin-scope/model.md) - exposes declarative `origin::View` over `rattle/scope_view::Rules` for subscriber exclusions and exact mounts

## Closes

- [#15265](https://github.com/moq-dev/moq/issues/15265)

## Related

- [Unify Session and moq-relay live auth onto dynamic origin::Scope](/quest/0.23/origin-scope/session.md) - coordinates live relay origin scoping and lease re-checks
- [Update dialed cluster peer kixel scopes in place without redialing](/quest/0.23.x/relay-dialed-peer-in-place-scope-update.md) - touches `moq-relay` `PeerScope` and `DialTarget`
