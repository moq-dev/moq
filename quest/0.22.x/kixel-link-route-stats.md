# [M] Count a Kixel link's announcements, withdrawals, and route closes in stats

## Goal

A MoQ session over a `kixel-00-wip` link reports the same announcement, withdrawal, and route-close statistics as the same exchange over `moq-lite-07` where both protocols share the behavior.

Boundaries and non-goals: drop `DRAIN` from scope because Kixel no longer sends `DRAIN` ([moq-dev/moq#13424](https://github.com/moq-dev/moq/pull/13424)); do not change `kixel-net` protocol behavior where it already differs from `moq-lite-07` (an over-deep requested prefix hits `Rooted::too_deep` and closes a Kixel link as `Malformed`, whereas `moq-lite-07` keeps the session open); keep `moq-net`'s public API unchanged (`phase = "additive"`, `just api-diff --deny` passes; `kixel-net` is exempt per [RELEASE.md](/RELEASE.md)); no wire or JS changes.

## Plan

Follow-up to [moq-dev/moq#13471](https://github.com/moq-dev/moq/pull/13471). Today `moq_net::stats::Session` implements only `refuse_looped`, `refuse_scoped`, and `route_changed` on `kixel_net::route::Stats` (`rs/moq-net/src/stats.rs:3880-3892`), leaving egress announcements, `DEAD` withdrawals, path refusals, and route-close counters at zero on `kixel-00-wip` links (ingress announcements are already counted by `origin::Producer`).

### 1. Extend `kixel_net::route::Stats` (`rs/kixel-net/src/route/mod.rs`)

- Add a `#[non_exhaustive] pub enum Close` with variants `Stalled`, `Malformed`, `Role`, `Unasked`, and `Other` (matching `moq_net::stats::RouteClose`, omitting the retired `Overrun` variant) and `From<route::Error>` mirroring `rs/moq-net/src/route.rs:10-19`.
- Add defaulted hooks on `kixel_net::route::Stats` (`rs/kixel-net/src/route/mod.rs:29-41`) so existing implementations keep compiling:
  - `fn announce(&self, path: &Path) -> Option<Box<dyn Send + Sync>>` (default `None`; returns an RAII guard dropped when the live claim ends or the plane drops).
  - `fn withdrawal_dead(&self, received: bool)` (default no-op).
  - `fn route_closed(&self, reason: Close)` (default no-op).
  - `fn refuse_path(&self, count: u64)` (default no-op, for claims too deep under the link's root).

### 2. Instrument the link's Route Streams (`rs/kixel-net/src/link/`)

- **Egress announcements (`answer.rs:314-415`, `rooted.rs`)**: when `Answer::sync` or `Answer::claims` emits `Route::Start`, call `stats.announce(&abs_path)` with the absolute broadcast path (`root.join(path)` through `Rooted`, matching `rs/moq-net/src/lite/publisher/routed.rs:1226,1437`, including mounted claims) and store the returned guard on `Told` / `Sent::claims`. Dropping the entry on `Route::End`, `Route::OfferEnd`, `Answer::edited`, `Plane::off`, or `Answer` drop ends the announcement automatically without leaks or double-counting.
- **Withdrawals (`answer.rs:164`, `heard.rs:260`)**: call `stats.withdrawal_dead(false)` when `Answer::output` queues `Route::Dead` and `stats.withdrawal_dead(true)` when `Heard::recv` receives `Route::Dead` (parity with `rs/moq-net/src/lite/publisher/routed.rs:758` and `rs/moq-net/src/lite/subscriber/routed.rs:804`). Do not add or count `DRAIN`.
- **Path refusals (`rooted.rs:125-135`, `heard.rs:372`)**: distinguish `self.root.join(path).is_err()` (`refuse_path(1)`) from grant or `Attach::takes` rejection (`refuse_scoped(1)`), matching `rs/moq-net/src/lite/subscriber/routed.rs:832-835`.
- **Route closes (`plane.rs`, `answer.rs`, `heard.rs`, `rooted.rs`)**: classify every route-layer error that terminates a `Plane` and report `stats.route_closed(reason)` once (parity with `rs/moq-net/src/lite/subscriber/routed.rs:374,841,846,1011,1102` and `rs/moq-net/src/lite/subscriber/route_stream.rs:305-591`):
  - `Stalled`: `Error::Timeout("a Route Stream stalled")` in `Running::poll_send` (`plane.rs:437`).
  - `Role`: routing Route Stream from a peer with `node: None` (`plane.rs:184`), route messages from a non-routing peer (`heard.rs:229`), and `route::Error::Role | Partial`.
  - `Unasked`: claim or route before the first `CLAIM_OK` (`heard.rs:203`), claim outside every requested prefix (`heard.rs:366`), and `route::Error::Unasked | Unrouted`.
  - `Other`: `Usage::take` limit errors (`Error::TooMany("claims")` at `heard.rs:33` for inbound peer routes, claims, and bytes past `Limits`, matching `routed.rs:841,846,1011`) and `route::Error::ZeroCost | UnknownNeighbor | Duplicate` (including `attach.node.connect` failure in `Plane::start` at `plane.rs:286` and `stream.price` at `plane.rs:365`).
  - `Malformed`: second Route Stream for one service (`plane.rs:157`), peer reset of its inbound Route Stream when the session is not already closing (`plane.rs:470`, matching `route_stream.rs:584-587`), malformed wire message (`plane.rs:471`), `Answer::request` violations (`answer.rs:102-135`), batch of claims not held by its route (`heard.rs:459`, matching `routed.rs:1102`), remaining `Heard` protocol violations (`heard.rs`), `route::Error::Malformed | Nested | UnknownPrefix`, and `Rooted::too_deep` (`rooted.rs:374`; note that `moq-lite-07` keeps the session open on an over-deep requested prefix at `rs/moq-net/src/lite/publisher/routed.rs:541`, whereas `kixel-net` closes the link as a protocol violation, so this case is counted as `Malformed` on Kixel rather than compared in cross-protocol parity).
  - Do not count clean finish (`Recv::Finished`), `ResetCode::NOT_SUPPORTED` (service off), peer `STOP_SENDING` of our outbound Route Stream (`plane.rs:265`, matching `route_stream.rs:436,483`), `Usage::present` limit errors (`heard.rs:43`, `plane.rs:380`, matching uncounted `answer.poll_charge` at `route_stream.rs:400`), transport/session failure (`Ended::Failed`), or `Error::Unauthorized` on a narrowed grant.

### 3. Implement hooks on `moq_net::stats::Session` (`rs/moq-net/src/stats.rs`, `routes.rs`)

- Implement the new `kixel_net::route::Stats` hooks on `moq_net::stats::Session` (`rs/moq-net/src/stats.rs:3880-3892`):
  - `announce` -> `Some(Box::new(self.egress(path.clone()).announce()))`
  - `withdrawal_dead(received)` -> `self.withdrawal(Withdrawal::Dead, received)`
  - `route_closed(reason)` -> `self.route_closed(...)` (mapping each `kixel_net::route::Close` variant to `RouteClose`)
  - `refuse_path(count)` -> `self.refuse_routes(RouteRefusal::Path, count)`
- Update the stale `moq-lite-07`-only doc comments in `rs/moq-net/src/stats/routes.rs:1,152` to cover `kixel-00-wip` links as well.

### 4. Verification

- Unit tests in `rs/kixel-net` exercising each `route::Stats` hook on a link (egress announce start/end on scoped, rooted, mounted, and routed claims plus drop cleanup; sent/received `DEAD`; path vs scope refusal; every `Close` variant and non-route closes).
- Parity tests in `rs/moq-net` running the same announcement, `DEAD` withdrawal, path refusal, and route-close scenarios over `kixel-00-wip` and `moq-lite-07` and asserting matching `stats::Session` readouts.
- Run `just check` and `just api-diff --deny`.

Public API: additive defaulted methods and `#[non_exhaustive]` `Close` enum on `kixel_net::route` (exempt from `api-diff`); no `moq-net` public API or wire change.

## Closes

- [#13474](https://github.com/moq-dev/moq/issues/13474)

## Related

- [moq-dev/moq#13471](https://github.com/moq-dev/moq/pull/13471) - added MoQ over `kixel-00-wip` links
- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - promotes `[kixel]` to default-on in `0.23`
