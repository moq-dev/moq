# [S] Coalesce HLS cold resolves and size rendition grids

## Goal

Keep concurrent cold `moq-hls::Server` lookups from duplicating upstream work, and
keep each rendition's grid `Groups::starts` index sized to the media it can fetch. Coalesce
one cold resolve per path with a shared in-flight future whose ownership survives the
first handler, cancel it only after the last waiter drops, and give every waiter its
own lease. Size each `grid::Grid`'s listed groups from that rendition's
`max_groups() + 1`, clamped to `MAX_SEGMENT_GROUPS + 1`.

Existing settled and lingering paths, identity URL/content semantics, cache behavior,
takeover behavior, `RESOLVE_TIMEOUT`, and `Server::broadcaster` semantics remain
unchanged. Public API: none. Wire: none.

## Plan

The current cold path is `Server::followed` in
`rs/moq-hls/src/server/mod.rs:563-583`, which builds one `resolve` future per
request. `Server::resolve` (`:585-673`) performs `origin.follow`, bounded
`origin.request`, catalog probing, `Inner::serve`, and insertion into
`Inner::broadcasts` (`:177-192`) without a shared in-flight entry. Add a private
pending map keyed by path. The first cold request installs an owned shared
resolution future. Same-name callers join it instead of repeating upstream follow,
catalog subscription, or `Inner::serve` work. The pending entry must outlive any one
handler, track its waiters, and cancel and remove itself only when the last waiter
drops or when resolution completes, times out, or errors. Each completed waiter must
take its own `Followed::lease()` so the per-request `Lease::served` flag is not
shared. Hold an internal lease on an installed `Followed` until every waiter has
taken or dropped its own lease, and perform that handoff plus pending-entry removal
under the `broadcasts` lock. Remove a pending entry only when its `Arc` still
matches the map entry, so a late drop cannot delete a newer resolve for the same
path. Preserve the existing `RESOLVE_TIMEOUT`, lingering fallback, and
`Server::broadcaster` behavior while the shared resolve runs.

`grid::Groups` (`rs/moq-hls/src/export/grid.rs:78-158`) uses the global
`MAX_LISTED = MAX_SEGMENT_GROUPS + 1` (`:91-92`) whenever `push` appends a group.
Carry a per-grid listed-group bound into the `Groups` instances created by
`grid::Grid`, using `min(rendition.max_groups() + 1, MAX_SEGMENT_GROUPS + 1)`.
Pass the rendition value at the production construction sites in
`rs/moq-hls/src/export/rendition/follow.rs:69-80` and
`rs/moq-hls/src/export/rendition/vod.rs:828-844`; leave the unrelated watch-grid
construction in `export/mod.rs` and the existing max-gap behavior alone. Preserve
the `Groups` shape consumed by segment rows and open segments in
`rs/moq-hls/src/export/segments.rs:126-139` and `:251-263`, and update the focused
grid/model constructors and tests as needed. A unit test must show a 2-second
rendition uses 2,001 listed starts and that the upper clamp remains 65,537.

The VOD scan has a separate `placed` deque bound at
`rs/moq-hls/src/export/rendition/vod.rs:1083-1103`; leave that independent
`MAX_SEGMENT_GROUPS` bound unchanged because this quest sizes `Groups::starts`, not
the scan's placement records. Audit the `Groups::last()` callers in
`vod.rs:1123-1153` and `rendition/follow.rs:518-545` so a truncated listed prefix
cannot change gap timing or a retired cut. An overfull segment remains unservable
as a gap, and tests must cover that behavior with a rendition-specific listed
bound.

When `push` counts an unlisted group, retain its true start so `last()` still
reports the real final group after the listed prefix is truncated. The internal
handoff hold must not call the ordinary lease-release path when it is dropped.
Transfer it to the last waiter, or use an equivalent private handoff that cannot
mark a newly catalogued path as used, so the existing linger timing remains
unchanged.

Keep the implementation local to `moq-hls`, with no new `Config` field or changes
to the existing server-wide, predecessor, eviction, or broadcaster policies. Run
focused deterministic tests for same-name single-flight, a first waiter dropping
while a second completes, cleanup after resolution timeout/error/last-waiter
cancellation, and per-rendition grid sizing, then retain the existing lifecycle,
cold-claim, identity, and segment tests.

## Related

- [#14269](https://github.com/moq-dev/moq/issues/14269) - maintainer decision narrowing the rejected server-wide proposal to targeted HLS bounds.
- [#14259](https://github.com/moq-dev/moq/pull/14259) - existing per-catalog and per-playlist HLS limits that remain in force.
- [/quest/0.22.0/security-hardening/README.md](/quest/0.22.0/security-hardening/README.md) - parent security-hardening milestone.
