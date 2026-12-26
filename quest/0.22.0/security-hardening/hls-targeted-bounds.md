# [S] Bound HLS cold resolves, predecessor tails, and grid indexes

## Goal

Keep each `moq-hls::Server` cold lookup and each rendition's retained group index
strictly bounded without changing stream correctness. Coalesce one cold resolve per
path, cap distinct cold resolves at 64 with an immediate HTTP `503 Service
Unavailable` (`Cache-Control: no-store`) or `Server::broadcaster` `None` when no
settled or lingering `Followed` can serve it, cap adopted open predecessor identities
at 16 while dropping the oldest on overflow, and size each `grid::Grid`'s listed
groups from that rendition's `max_groups() + 1`, clamped to
`MAX_SEGMENT_GROUPS + 1`.

Boundaries are private implementation limits. Existing settled and lingering paths,
identity URL/content semantics, cache behavior, takeover behavior, `RESOLVE_TIMEOUT`,
and playlist correctness remain unchanged. Public API: none. Wire: none.

## Plan

The current cold path is `Server::followed` in
`rs/moq-hls/src/server/mod.rs:563-583`, which builds one `resolve` future per
request. `Server::resolve` (`:585-673`) performs `origin.follow`, bounded
`origin.request`, catalog probing, `Inner::serve`, and insertion into
`Inner::broadcasts` (`:177-192`) without a shared in-flight entry or a concurrent
limit. Add a private in-flight map keyed by path and a 64-slot guard. The first cold
request owns the shared resolution future and one slot. Same-name callers await that
future. A settled `Followed` still returns its lease immediately, and an unsettled
entry can return its lingering lease when no cold slot is available. When there is
no such entry and all 64 slots are occupied, return a new internal capacity outcome
without starting upstream work. Release the slot and remove the pending entry on
success, timeout, error, and future drop or cancellation, including races that find a
new listing while installing the result. Map that outcome in
`rs/moq-hls/src/server/routes.rs:959-970` to `503` through the existing `no-store`
refusal helper. The pending entry owns the shared resolution independently of the
first handler, so one dropped waiter cannot cancel or restart work needed by another.
Track waiters and cancel only when the last one drops. On completion, each caller
must take its own `Followed::lease()` so the per-request `Lease::served` flag is not
shared. `Server::broadcaster` already maps an unsuccessful lookup to `None`; the
server-wide 64-slot refusal and the absence of fairness buckets are the maintainer's
settled narrow bound for this quest. The maintainer's closing decision on
[#14269](https://github.com/moq-dev/moq/issues/14269#issuecomment-8103325047)
explicitly selects single-flight and bounded cold resolution as one of the three
narrow gaps for this minimal targeted quest.

`Followed::adopt` (`rs/moq-hls/src/server/mod.rs:435-450`) currently copies every
open entry from `Identities::by_id` (`:212-226`), while `forget_closed` (`:452-458`)
only removes closed entries. Track predecessor insertion order privately, retain at
most 16 open predecessors when adopting a replacement, and evict the oldest
predecessor entry before inserting newer ones. Keep the current identity separately
from that predecessor cap, and remove evicted or closed identities from the order as
well. Add a deterministic takeover test that keeps predecessors open, exceeds 16,
and proves the oldest is dropped while the map stays bounded.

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
grid/model constructors and tests as needed. A paused-time or unit test must show a
2-second rendition uses 2,001 listed starts and that the upper clamp remains
65,537.

Keep the implementation local to `moq-hls`, with no new `Config` field, server-wide
broadcast ledger, fair-share bucket, LRU policy, or blocking broadcaster behavior.
Run focused deterministic tests for same-name single-flight, a first waiter dropping
while a second completes, the 64-name ceiling, slot release after
timeout/error/cancellation, the 16-predecessor takeover bound, the `503`/`no-store`
router response, and per-rendition grid sizing, then retain the existing lifecycle,
cold-claim, identity, and segment tests.

## Related

- [#14269](https://github.com/moq-dev/moq/issues/14269#issuecomment-8103325047) - maintainer decision closing the server-wide proposal and selecting three targeted bounds.
- [#14259](https://github.com/moq-dev/moq/pull/14259) - existing per-catalog and per-playlist HLS limits that remain in force.
- [/quest/0.22.0/security-hardening/README.md](/quest/0.22.0/security-hardening/README.md) - parent security-hardening milestone.
