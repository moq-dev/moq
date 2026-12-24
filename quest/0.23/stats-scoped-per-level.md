# [L] Scope opt-in .stats per path level and bound Registry path cardinality

## Goal

Replace the global `.stats/node/<node>` layout and `stats.roots` in `0.23` (`phase = "breaking"`) with opt-in per-level `.stats` views that inherit normal path permissions (preventing a stats grant from exposing unauthorized subpaths or trailing capability secrets), while automatically bounding per-broadcast entry cardinality in `moq_net::stats::Registry` for high-cardinality ephemeral subpaths.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12532](https://github.com/moq-dev/moq/issues/12532)):

- ✅ Reshaped from raw path-collapsing rules into making `.stats` opt-in and scoped per path level so stats inherit path permissions, plus cardinality bounds in `moq_net::stats::Registry` (rejected: skipping for later; closing; keeping a single global `.stats` with path-collapse rules alone).
- ✅ Replace global `.stats/node/<node>` and `stats.roots` directly in `0.23` (`phase = "breaking"`) with opt-in per-level `.stats` sharing normal path permissions so only one stats layout exists (rejected: additive on-demand `<prefix>/.stats/...` in `0.22.x` alongside legacy global `.stats`/`stats.roots`).
- ✅ Bound `moq_net::stats::Registry` per-broadcast entry cardinality automatically via per-prefix entry caps with parent-prefix overflow rollup (matching `moq.pro`'s prefix-level rollup model), keeping totals exact with minimal config (rejected: declarative prefix-depth collapse rules and programmatic path-mapper hooks on config).

Decided 2026-12-20 (maintainer, `/quest-import` of [#12708](https://github.com/moq-dev/moq/issues/12708)):

- ✅ Fold [#12708](https://github.com/moq-dev/moq/issues/12708) into this `0.23` per-level `.stats` redesign so per-level `.stats` exposes only the node's own view without shadowing sibling subtrees (such as function handles `<root>/<prefix>/fn/**`) or other nodes' stats (`<root>/<prefix>/node/<other>`), deferring downstream `kixel-ai/kixel.ai` PR #674 (`quest/m1/fleet/stats-every-mesh.md`) until `0.23` (rejected: adding an additive `0.22.x` `mount_exact` / `mount_stats` opt-out before `0.23`; closing `#12708` as superseded without tracking its non-shadowing requirements).

Context: today `moq-relay` publishes one global `<prefix>/node/<node>` broadcast when `stats.mode = full`, plus an optional single-level `stats.roots` view mounted read-only at `<root>/<prefix>` (`rs/moq-relay/src/cluster.rs:2741-2765`, `rs/moq-relay/src/stats.rs:126-135`, `rs/moq-stats/src/produce.rs:75-87`). `Cluster::mounted()` unconditionally calls `mount_stats` for non-empty roots when `stats.roots` is enabled, mounting the entire `<root>/<prefix>` subtree read-only and shadowing sibling subtrees (like `<root>/<prefix>/fn/**`) and other nodes' stats (`<root>/<prefix>/node/<other>`) for embedders admitting peers or uplinks under a root. Meanwhile a reader granted stats access sees every subpath beneath that root (including unauthorized subpaths or trailing secrets), and `moq_net::stats::Registry` tracks one entry per full broadcast path without a cardinality bound for ephemeral subpaths.

- **Per-level `.stats` scoping (`rs/moq-relay/src/stats.rs`, `rs/moq-relay/src/cluster.rs`, `rs/moq-stats/src/produce.rs`)**:
  - Remove the legacy global `.stats/node/<node>` layout and `stats.roots` config/mounting in `0.23` so only one opt-in per-level `.stats` layout exists.
  - Serve opt-in `<prefix>/.stats/...` scoped to `<prefix>` so any subscriber holding a `subscribe` grant on `<prefix>` (and permitted hidden-path access) sees only traffic and broadcasts at or under `<prefix>`, named relative to `<prefix>`, without exposing sibling or parent paths.
  - Expose only this node's own stats path(s) under `<prefix>/.stats/...` without mounting or shadowing the rest of `<prefix>/.stats`: sibling subtrees under `<prefix>/.stats` (such as `<prefix>/.stats/fn/**`) and other nodes' stats (`<prefix>/.stats/node/<other>`) must remain reachable and routable for embedders (like `kixel-ai/kixel.ai`) admitting peers or uplinks under a root or sub-root.
  - Ensure this node's stats view under `<prefix>/.stats/...` remains read-only (no session can publish over this node's stats) and excluded from media totals.
- **Registry cardinality bounds (`rs/moq-net/src/stats.rs`, `rs/moq-stats/src/produce.rs`, `rs/moq-relay/src/stats.rs`)**:
  - Bound per-broadcast entry cardinality inside `moq_net::stats::Registry` automatically via per-prefix entry caps with parent-prefix overflow rollup (matching `moq.pro`'s prefix-level rollup model), so ephemeral trailing path segments cannot grow memory or blow past the 32 MiB stats frame limit while keeping tier/prefix totals exact and monotonic with minimal config.
- **Security scan (2026-12-15)**: build a level's view only when someone reads it, as `moq-stats` root views do for `stats.roots`: list its counter tracks through a `broadcast::Lister`, create each on request, and retire an unread view with its last session. A bucket whose track ended can start again under a new epoch at any depth (ANT-2026-2X7Z6BIO).
- **Verification**:
  - Unit and integration tests in `rs/moq-net`, `rs/moq-stats`, and `rs/moq-relay` verifying (1) a session scoped to `<prefix>` reads only `<prefix>`'s broadcasts through `<prefix>/.stats/...` and cannot read unauthorized subpaths or publish over this node's stats, (2) per-level `.stats` does not shadow sibling subtrees under `<prefix>/.stats` (such as `<prefix>/.stats/fn/...`) or other nodes' stats (`<prefix>/.stats/node/<other>`) when an embedder admits peers or uplinks under a root or sub-root, and (3) ephemeral high-cardinality subpaths stay bounded in `Registry` and frames via parent-prefix overflow rollup without losing total traffic counts.
  - Update `doc/concept/stats.md` and `doc/bin/relay/config.md` for the `0.23` layout and removal of `stats.roots`, and mark the PR title with `!` documenting migration from global `.stats`/`stats.roots`.

Public API & wire: breaking in `0.23` (`phase = "breaking"`): removes `stats.roots` and replaces the global `.stats/node/<node>` layout with opt-in per-level `<prefix>/.stats/...` views, plus automatic per-prefix entry cap and parent-prefix overflow rollup in `moq_net::stats::Registry`.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-2X7Z6BIO.
```

## Closes

- [#12532](https://github.com/moq-dev/moq/issues/12532)
- [#12708](https://github.com/moq-dev/moq/issues/12708)

## Related

- PR [#12566](https://github.com/moq-dev/moq/pull/12566) cleaned up unpublished `moq_net::stats` fields ahead of this work.
- PR [moq-dev/moq#12576](https://github.com/moq-dev/moq/pull/12576) deprecates `moq_relay::stats::Config::enabled` ahead of this work.
- [Drop legacy stats.enabled from moq-relay](/quest/0.23/relay-drop-stats-enabled.md) - `0.23` relay stats config cleanup
- [kixel-ai/kixel.ai#674](https://github.com/kixel-ai/kixel.ai/pull/674) - downstream multi-mesh stats adoption deferred until `0.23`
