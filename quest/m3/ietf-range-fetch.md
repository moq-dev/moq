# [L] A relay answers a range FETCH by its upstream source

## Goal

A relay answers a downstream `FETCH` spanning more than one group, in any
protocol (a moq-transport Standalone `FETCH` or draft 20+ fill, or a lite-07
range), with exactly what its upstream would answer. How depends on the
upstream source the track comes from, decided inside moq-net:

- **lite-07 upstream:** answer from the cache plus an upstream lite-07 fill
  for the groups the cache cannot prove.
- **moq-transport upstream:** proxy the `FETCH` upstream as-is, range
  included.
- **lite-05/06 upstream:** serve cached groups only and refuse the rest.

A lite-07 viewer behind a moq-transport peer link then gets the groups the
origin still holds instead of `not found`, and a moqx edge in front of a
moq-relay origin, or two moq-net relays chained over moq-transport, replays
history in one request.

Not here: a hole-marker extension of our own (deleted under the IETF scope
freeze), and JS, whose publisher refuses every `FETCH`.

## Plan

Decided 2026-12-04 (maintainer,
[moq-dev/moq#10611](https://github.com/moq-dev/moq/issues/10611)): ✅ how a
relay answers a downstream range `FETCH` (any protocol) depends on its
upstream source, inside moq-net: a lite-07 upstream is answered from cache plus
an upstream lite-07 fill, since GROUP_END, SUBSCRIBE_DROP/SKIP, and Previous
Start prove each group in the range either held or never produced; a
moq-transport upstream gets the `FETCH` proxied as-is; a lite-05/06 upstream
(no FETCH since [moq-dev/moq#10590](https://github.com/moq-dev/moq/pull/10590),
no GROUP_END or drops, so holes cannot be proven) serves cached groups only
and refuses the rest. Moved m4 → m3 (rejected: keep in m4; "subscribers
split, publishers stay single-group", the first version of #10611). This
supersedes the 2026-11-12 `/quest-import` decision of
[moq-dev/moq#8577](https://github.com/moq-dev/moq/issues/8577) (a narrow m4
quest answering only ranges whose holes the copy proves via Prior Group ID
Gap) and lifts [moq-dev/moq#7204](https://github.com/moq-dev/moq/pull/7204)'s
one-group refusal.

- The cache rule holds throughout: a cached answer only covers what upstream
  would provably answer. On a lite-07 upstream, a group neither cached nor
  proven (held or never produced) goes into the upstream fill; it is never
  guessed as a hole. A drop judged under a narrower budget or range proves
  nothing for a wider `FETCH`.
- The source choice lives in moq-net behind its API; code outside it never
  branches on the negotiated version.
- Both refusals in `rs/moq-net/src/ietf/publisher.rs` (Standalone `FETCH`
  admission, and `judge` for the draft 20+ forms) give way to this. Groups go
  out in order on the one fetch stream, the next group fetched only when the
  stream has room, stopping when the requester cancels; a moq-transport
  downstream marks proven holes with End of Non-Existent Range (`0x8C`).
  Bound it the way one-group fetches are bounded; the relay keeps any limit
  on groups per `FETCH`.
- Timestamp key spaces: a range whose key space is huge (timestamp keys)
  must be answered from known group status, never by walking every key
  ([moq-dev/moq#10030](https://github.com/moq-dev/moq/pull/10030) measured
  per-key fetching never finishing).
- Update the "History is served one group at a time" entry in
  `doc/concept/standard.md`, and the scope paragraph above it, which names
  a multi-group `FETCH` as refused.
- When this lands, move the cross-relay drill's transport-link subscriber to
  lite-07 (its TODO, from
  [moq-dev/moq#10601](https://github.com/moq-dev/moq/issues/10601)).

Test on each upstream source (lite-07, moq-transport drafts 18, 20, and 22,
lite-05/06) and downstream protocol: a range over cached groups and proven
holes is answered in order; a lite-07 upstream fills unknown groups rather
than refusing; a moq-transport upstream sees the same range it was asked;
a lite-05/06 upstream refuses any uncached group; an upstream that reports G
stale for a narrow subscriber while still holding G gets G or a refusal for
a wider `FETCH` covering G, never a hole; and a chain of two moq-net relays
over moq-transport replays a multi-group run. Run the interop suite with
`--all`.

Public API: none. Wire: none (existing messages only).

## Closes

- [#8577](https://github.com/moq-dev/moq/issues/8577) - a Standalone FETCH that spans more than one group is refused
- [#10611](https://github.com/moq-dev/moq/issues/10611) - a lite-07 range behind a moq-transport peer link gets `not found` for groups the origin holds
