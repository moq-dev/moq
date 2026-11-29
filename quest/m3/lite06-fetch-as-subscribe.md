# [M] Fill a group from a lite-05/06 upstream with a bounded SUBSCRIBE

## Goal

When a relay or client misses its cache behind a lite-05/06 upstream (relay
HTTP `/fetch`, HLS export, `moq fetch`, ffi `fetch_group`), it fills the group
with a frame-bounded lite-06 SUBSCRIBE instead of a lite-06 FETCH, in Rust and
JS, wherever that SUBSCRIBE gives the same terminal answer (including a miss).
Whatever client-side FETCH code that leaves unused is deleted, ideally all of
it: `FetchServeRun` and the `supports_fetch` branch of `take_fill` in
`rs/moq-net/src/lite/subscriber.rs`, and `#runFetch` in
`js/net/src/lite/subscriber.ts`. Any case the SUBSCRIBE can't answer the same
way keeps FETCH. Released peers see no change.

Non-goals: the server side of lite-05/06 FETCH (`FetchServe`,
`rs/moq-net/src/lite/fetch.rs`, `js/net/src/lite/fetch.ts`) stays, since
released `moq fetch`, ffi `fetch_group` and released relays' HLS fills send
FETCH. The per-key fill walk stays until
[lite-07 mesh](/quest/m5/lite07-mesh.md) clears.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on legacy lite support):

- ✅ Replace it with a bounded SUBSCRIBE (rejected: refuse with
  `NOT_SUPPORTED`, which breaks HLS and `/fetch` from released publishers on a
  cold cache; keep it). lite-06 SUBSCRIBE already carries frame bounds, and
  [moq-dev/moq#9377](https://github.com/moq-dev/moq/pull/9377) already asks a
  run of missed keys this way, so a single group is that run's one-key case.
  Reuse that path rather than adding a second one.
- The SUBSCRIBE must give the same terminal answer FETCH does. A group the
  upstream no longer holds on a still-live track must end as a miss
  (`NotFound`, a 404 on relay `/fetch`), not park until the track finishes as
  a capped SUBSCRIBE does today (`Fetching::poll` and the cap wait in
  `rs/moq-net/src/model/track.rs`). If a lite-05/06 upstream gives the
  bounded SUBSCRIBE no way to report that miss, keep FETCH for that case and
  say so in the PR rather than turn a 404 into a timeout.
- m3: it changes no API or behavior a release sees, so the cut does not wait
  on it.

Public API: none. Wire: none (a lite-05/06 upstream receives a SUBSCRIBE where
it used to receive a FETCH).

## Related

- [Refuse time-addressed subscriptions over a lite-05/06 copy](/quest/m2/lite06-refuse-anchors.md) - the other lite-05/06 cleanup from the same decision
