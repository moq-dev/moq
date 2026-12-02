# [M] moq_hls::Server evicts idle broadcasts, takes per-request options, waits for a cold index, and coalesces segment fetches

## Goal

`moq_hls::Server` supports idle eviction and per-request embedder scoping and
hooks, so downstream gateways delegate to `Server` instead of duplicating
broadcaster pools; cold edges wait or fetch on demand instead of returning
spurious 404s before `WatchMedia` finishes indexing; and concurrent requests
for the same segment share one fetch and transmux pass. An ended broadcast's
tail lingers until its path goes idle, whether it ended cleanly or by
disconnect.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS audit):

- ✅ Upgrade `moq_hls::Server` with idle eviction and scoping/hooks so
  embedders delegate to `Server` (rejected: keeping a parallel custom pool in
  embedders and exposing `include`/`identity` checks on `Broadcaster`).
- ✅ Fix cold-edge segment 404s (rejected: relying on player retries).

Decided 2026-12-01 (maintainer, /quest-import of
[#10151](https://github.com/moq-dev/moq/issues/10151)):

- ✅ Metadata-only `WatchMedia` indexing, this quest's former part 1, moved to
  [HLS metadata indexing](/quest/m3/hls-metadata-indexing.md), so this lands
  without it (rejected: one PR held until the meta prerequisites land).
- ✅ The lingering tail keeps the last renditions the catalog listed, so a
  clean local end (track writers dropped before the route) lingers like a
  disconnect (rejected: a clean end is final and serves nothing). The branch
  still lets the catalog empty first, so its ended tail lists nothing and its
  URLs answer `unknown rendition`; fix that here.
- ✅ Land before the `0.22.0` cut, as m2 work: the branch breaks
  `moq_hls`'s API (`Server::new(origin, server::Config)`,
  `Server::respond(&route, Request)`), which cannot ship in a patch (rejected:
  m3 for the next breaking release; keeping the old signatures as shims). It
  stays at this m3 path while its branch claims it, so the
  [cut](/quest/m3/release/cut.md) requires it directly; `quest mv` it to m2 if
  the claim is released first. Put the migration note in the PR's Impact
  section; the release cut writes it into `MIGRATE.md`.

Resume from branch `quest/m3/hls-server-lifecycle` (closed draft
[moq-dev/moq#10135](https://github.com/moq-dev/moq/pull/10135)), which
implements the scope below. Kept from it: idle linger fixed at the playlist
window plus 30 s (`IDLE_GRACE`); `named` on `server::Config`, so a refused
minted identity is never subscribed to; refusals as short `no-store`
plain-text reasons rather than a typed enum; the cold-index wait in the route,
bounded by a public `server::READY_TIMEOUT`, leaving `Rendition::segment`
immediate; and coalescing through `futures::future::Shared`.

Scope in `rs/moq-hls`:

1. **Idle eviction and embedder hooks on `moq_hls::Server` (`src/server/`):**
   - Add configurable idle eviction to `Server`'s broadcaster pool so
     long-lived streams tear down subscriptions when no HTTP requests arrive.
   - Expose per-request scoping/hooks on `Server` (tenant/origin scoping,
     live-only mode without lingering tail, rejecting `Minted` identities,
     auth/error mapping, packaging/query stamping) so embedders get `include`
     routing and hashed `Identity` validation on `Media`, `Init`, and `Segment`
     requests without reimplementing pooling.
2. **Cold-edge segment lookup (`src/export/rendition.rs`, `src/server/routes.rs`):**
   - When `rendition.segment(&id)` misses on a newly opened broadcaster (where
     `broadcaster.ready()` fired as soon as another rendition, typically audio,
     listed one segment), wait boundedly for that rendition's `WatchMedia` to
     index the requested segment (or fetch on demand by grid time via bounded
     `SUBSCRIBE`) instead of returning an immediate synchronous 404.
3. **Segment transmux coalescing (`src/export/rendition.rs`):**
   - Coalesce concurrent `Rendition::segment()` requests for the same segment
     so N concurrent viewers or cache PoPs trigger one group fetch and one
     fMP4 transmux pass. Key the shared work by the resolved owner row and the
     publisher run (`Id.generation`), not `(rendition, tag, segment)`: a
     restart reuses tags and segment numbers on the same `Rendition`, so a
     new-run request could join an old-run fetch. Each waiter still runs its
     own `authorize()` and generation check on the shared result.

Public API: the branch breaks `Server::new(origin, server::Config)` and
`Server::respond(&route, Request)`, with a migration in
[moq-dev/moq#10135](https://github.com/moq-dev/moq/pull/10135)'s Impact, and
adds `server::READY_TIMEOUT`. Breaking, so it lands before the `0.22.0` cut,
which requires it. Wire: none beyond the Identity rename
([moq-dev/moq#9720](https://github.com/moq-dev/moq/pull/9720)).

## Closes

- [#10151](https://github.com/moq-dev/moq/issues/10151) - Server evicts idle broadcasts, takes per-request options, coalesces segment fetches, and waits for a cold index

## Related

- [HLS metadata indexing](/quest/m3/hls-metadata-indexing.md) - the metadata-only indexing split from this quest
