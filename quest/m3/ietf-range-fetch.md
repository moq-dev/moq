# [L] A relay answers a range FETCH by its upstream source

## Goal

A relay answers a downstream `FETCH` spanning more than one group, in any
protocol (a moq-transport Standalone `FETCH` or draft 20+ fill, or a lite-07
range), as well as a single-group implicit-`Largest` `FETCH` (`Relative(1)`,
`Absolute { end: None }`, `Unfiltered` on drafts 20/22/23) on a `moq-transport`
upstream, with exactly what its upstream would answer. How depends on the
upstream source the track comes from, decided inside moq-net:

- **lite-07 upstream:** answer from the cache plus an upstream lite-07 fill
  for the groups the cache cannot prove.
- **moq-transport upstream:** proxy the `FETCH` upstream as-is, range
  included.
- **lite-05/06 upstream:** serve cached groups only and refuse the rest.

A lite-07 viewer behind a moq-transport upstream link then gets the groups the
origin still holds instead of `not found`, and a moqx edge in front of a
moq-relay origin, or a moq-relay proxying a range to a `moq-transport` edge
publisher, replays history in one request.

Not here: a hole-marker extension of our own (deleted under the IETF scope
freeze), and JS multi-group `FETCH` (JS single-group `FETCH` serving is restored
in [ietf-js-fetch](/quest/m3/ietf-js-fetch.md)).

## Plan

Decided 2026-12-04 (maintainer,
[moq-dev/moq#10611](https://github.com/moq-dev/moq/issues/10611)): ✅ how a
relay answers a downstream range `FETCH` (any protocol) depends on its
upstream source, inside moq-net: a lite-07 upstream is answered from cache plus
an upstream lite-07 fill, since GROUP_END, SUBSCRIBE_DROP/SKIP, and Previous
Start account for each group in the range (see the cache rule below); a moq-transport upstream gets the
`FETCH` proxied as-is; a lite-05/06 upstream (no FETCH since
[moq-dev/moq#10590](https://github.com/moq-dev/moq/pull/10590), no GROUP_END
or SUBSCRIBE_SKIP, so holes cannot be proven) serves cached groups only and
refuses the rest. Moved m4 → m3 (rejected: keep in m4; "subscribers
split, publishers stay single-group", the first version of #10611). This
supersedes the 2026-11-12 `/quest-import` decision of
[moq-dev/moq#8577](https://github.com/moq-dev/moq/issues/8577) (a narrow m4
quest answering only ranges whose holes the copy proves via Prior Group ID
Gap) and lifts [moq-dev/moq#7204](https://github.com/moq-dev/moq/pull/7204)'s
one-group refusal.

- The cache rule holds throughout: a cached answer only covers what upstream
  would provably answer. Only GROUP_END and SUBSCRIBE_SKIP prove a group
  never produced (a hole, `0x8C` on moq-transport). An upstream
  SUBSCRIBE_DROP or SUBSCRIBE_OLD proves nothing for a `FETCH` (the group may
  still be held further up), so that group goes into the upstream fill. A
  group this relay's cache evicted or expired is likewise uncached and goes
  into the fill; only the origin publisher's own cut, eviction, or expiry
  (no upstream) counts as gone, and never as a hole. lite-07's `GROUP`
  header no longer carries Previous Start
  (`/quest/m2/lite07-wire-invariants/cache-gap-soundness.md`), so the
  issue's mention of it maps to GROUP_END. On a lite-07 upstream, a group neither
  cached nor proven goes into the upstream fill.
- Open: on a lite-05/06 upstream, whether a range with any uncached group is
  refused whole (recommended: matches today's whole-range refusal and needs
  no per-group unknown marker) or answered partially with the uncached
  groups marked unknown.
- The source choice lives in moq-net behind its API; code outside it never
  branches on the negotiated version.
- Every one-group refusal (and `moq-transport`-upstream implicit-`Largest`
  refusal) in `rs/moq-net/src/ietf/publisher.rs` gives way to this:
  `FetchOpen::admitted` (Standalone `FETCH`), `PrepareFetch::judge` (draft 20+
  `FETCH` forms, routing implicit-`Largest` filters on a `moq-transport`
  upstream before resolving against the local cache edge so a finished cached
  group `G` one group behind upstream's `G+1` is never served in place of
  `G+1`), `poll_settle` (open live `largest_filter` refusal on a
  `moq-transport` upstream), and `fill_range`/`RunFill` (draft 20+
  `SUBSCRIBE`/`REQUEST_UPDATE` fills).
- Mixed-draft `moq-transport` upstream translation: because
  [ietf-timestamp-ids-all-drafts](https://github.com/moq-dev/moq/pull/10632)
  lands first in `m2`, every supported `moq-transport` draft (18, 20, 22, and
  23) uses identical `moq-timestamp-03` Group IDs and Object IDs on timed tracks
  (and identical dense ordinals on untimed tracks), so no cross-draft Object ID
  translation is needed. On a draft-20/22/23 upstream, forward
  `FetchType::Filtered` (`Relative(1)`, `Absolute`, `Unfiltered`) directly;
  when forwarding an implicit-`Largest` filter (`Relative(1)`,
  `Absolute { end: None }`, `Unfiltered`) to a draft-20/22 upstream (which can
  answer with a live-capped prefix and clean FIN, indistinguishable from a
  finished group on drafts 20/22), pass the proxied response straight through
  to the downstream requester without caching or finishing its final group `G`
  as complete in the relay's cache (only finishing `G` in cache when upstream
  proves the group end, such as draft-23 `EndOfGroup`/`EndOfTrack`), and map
  the upstream cutoff between wire encodings across mixed-draft hops (when
  serving a draft-23 downstream from a draft-20/22 upstream, populate
  `REQUEST_OK.largest` from upstream's `FETCH_OK.end_location` rather than
  dropping it; in the reverse direction, populate draft-20/22
  `FETCH_OK.end_location` from upstream's `REQUEST_OK.largest` or requested
  end). A draft-18
  upstream cannot encode `FetchType::Filtered`, so only ranges with a
  wire-equivalent draft-18 `Standalone` request translate cleanly: explicit
  bounded ranges (`Absolute` with an explicit end, or `lite-07` bounded group
  ranges, converting inclusive object ends to draft-18 exclusive `object + 1`
  and whole-group ends to object `0`), or implicit-`Largest` filters on a
  finished track whose final group is proven (translated to exact `Standalone`
  bounds). An implicit-`Largest` filter (`Relative(1)`,
  `Absolute { end: None }`, `Unfiltered`) on a live draft-18 upstream has no
  wire-equivalent standalone request (translating to whole-group `Standalone`
  fails on an open live group or resolves a stale local edge), so refuse it
  cleanly with `NOT_SUPPORTED`.
- Proxying a range also needs `ietf/subscriber.rs` to accept
  `FetchObject::EndOfRange`, which it now refuses. An answer built from the
  cache follows [ietf-live-fetch-cap](/quest/m3/ietf-live-fetch-cap.md)'s
  live-group rule: implicit-`Largest` filters cap at `Largest Object` on origin
  and `lite` upstreams; explicit whole-group or past-edge ranges never cap an
  open live final group in place (on drafts 18/20/22 stop before it via
  `FETCH_OK.end_location` or refuse it; on draft 23, which has no
  `End Location` so closing cleanly without `LARGEST_OBJECT` makes a reader
  mark the omitted live group nonexistent, emit an explicit unavailable-range
  `EndOfRange` for the open live final group or refuse the request with
  `NOT_SUPPORTED` if the reply cannot express it); a `moq-transport` upstream
  proxies the `FETCH` upstream before resolving the local edge instead of
  guessing a live edge from cache; and a start past `Largest Object` stays
  `INVALID_RANGE`. Groups go
  out in order on the one fetch stream, the next group fetched only when the
  stream has room, stopping when the requester cancels; a moq-transport
  downstream marks proven holes with End of Non-Existent Range (`0x8C`).
  Bound it the way one-group fetches are bounded; the relay keeps any limit
  on groups per `FETCH`.
- Timestamp key spaces: a range whose key space is huge (timestamp keys)
  must be answered from known group status, never by walking every key
  ([moq-dev/moq#10030](https://github.com/moq-dev/moq/pull/10030) measured
  per-key fetching never finishing).
- Update `doc/concept/standard.md` wherever it names a multi-group `FETCH`
  or wider fill as refused: the scope paragraph, "History is served one
  group at a time", and "Refused, not fatal".
- When this lands, move the cross-relay drill's transport-link subscriber to
  lite-07 (its TODO in `rs/moq-relay/tests/drills.rs`, from
  [moq-dev/moq#10601](https://github.com/moq-dev/moq/issues/10601); if
  [drop-moq-cluster](/quest/m3/kixel-net/drop-moq-cluster.md) lands first, it
  replaces any remaining `PeerLink::Transport` cluster drill with a lite or
  Kixel peer drill) and test `moq-transport` range proxying through a relay
  connected to a `moq-transport` edge publisher (not a `cluster.connect`
  relay-to-relay `moq-transport` link, which `drop-moq-cluster` disallows in
  `0.23` wire phase).

Test on each upstream source (lite-07, moq-transport drafts 18, 20, 22, and 23,
lite-05/06) and downstream protocol: a range over cached groups and proven
holes is answered in order; a lite-07 upstream fills unknown groups rather
than refusing; a moq-transport upstream sees the same range it was asked;
a lite-05/06 upstream refuses any uncached group; an upstream that reports G
stale for a narrow subscriber while still holding G gets G or a refusal for
a wider `FETCH` covering G, never a hole; a relay with a draft-20/22/23
`moq-transport` upstream proxies a downstream draft-20/22/23 `Relative(1)`
`FETCH` upstream before local edge resolution both when the live group is open
(passing a draft-20/22 live-capped prefix through without caching or finishing
`G` as complete in the relay's cache so later readers do not see a truncated
`G`) and when the relay's newest cached group `G` is finished while upstream
has already published objects in `G+1` (returning `G+1`, never stale `G`); on
draft 23, a cache-built explicit range ending in an open live group either
emits an unavailable-range `EndOfRange` for that group or refuses the request
so the reader never records the live group as nonexistent; on a mixed-draft path with a draft-22 upstream and a draft-23 downstream, a
live `Relative(1)` prefix ending at `(G, 9)` preserves that cutoff in draft 23's
`REQUEST_OK.largest` (`{ G, 9 }`); on a mixed-draft path with a draft-18
upstream and a draft-22 downstream, an explicit bounded `Absolute` range
translates to draft-18 `Standalone` and succeeds while a live `Relative(1)`
refuses cleanly with `NOT_SUPPORTED`; and a relay proxying a multi-group run from a `moq-transport`
edge publisher replays the full range. Run the interop suite with `--all`.

Public API: none. Wire: none (existing messages only).

## Closes

- [#8577](https://github.com/moq-dev/moq/issues/8577) - a Standalone FETCH that spans more than one group is refused
- [#10611](https://github.com/moq-dev/moq/issues/10611) - a lite-07 range behind a moq-transport peer link gets `not found` for groups the origin holds

## Required

- [Cap live-group moq-transport FETCH at Largest Object](/quest/m3/ietf-live-fetch-cap.md) - settles the single-group live-group capping and `poll_settle` refusal rule before range proxying lifts the `moq-transport`-upstream refusal

## Related

- [Restore single-group moq-transport FETCH serving in js/net](/quest/m3/ietf-js-fetch.md) - restores single-group FETCH serving in JavaScript
- [Remove moq-cluster](/quest/m3/kixel-net/drop-moq-cluster.md) - once `moq-cluster` drops in `0.23` wire phase, `moq-transport` becomes edge-only (single-hop `moq-transport` upstream range `FETCH` proxying stays, while relay-to-relay `moq-transport` clustering is removed)
