# [M] Stop holding track finish on a silent replaced route once the serving route settles missing keys

## Goal

When a publisher roams onto a new connection (leaving its old connection silent
without a close frame) and finishes a track through `moq-relay`, a subscriber
sees track finish once the serving route has finished the track and accounted
for every missing key, rather than waiting for the old connection's QUIC idle
timeout (~9 s in the `nat-rebind` voice benchmark).

Non-goals: adding a fixed grace timer; shortening QUIC idle timeouts; wire
changes; hand-written `js/net` (retiring in `0.23` per
[retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)).

## Plan

Imported 2026-12-23 from
[moq-dev/moq#13385](https://github.com/moq-dev/moq/issues/13385).

Decided 2026-12-23 (maintainer, `/quest-import` of
[#13385](https://github.com/moq-dev/moq/issues/13385)):
- Track finish may stop waiting on a dead replaced route once the serving route
  accounts for every missing key (rejected: fixed grace timer, shorter QUIC
  idle timeouts).
- Rust-only (`rs/moq-net`), no `js/net`, no wire changes.

### Verified code paths on `main`

- `rs/moq-net/src/model/resume/reader.rs:1615-1628`: `poll_peek_group` calls
  `let waits = self.let_go(delivered, waiter);` and then `self.poll_end(...)`
  (`reader.rs:1751-1788`). When `poll_end` returns `Some(Poll::Ready(Ok(None)))`
  while `drained && waits` is true (`reader.rs:1626`), the reader returns
  `Poll::Pending` and holds track finish until every replaced copy stops
  returning `Retains::Wait`.
- `rs/moq-net/src/model/resume/copy.rs:475-591`: `Copy::retains` sets
  `grace = Duration::MAX` when `self.track.is_proven()` (`copy.rs:483-486`,
  from culprit [moq-dev/moq#9686](https://github.com/moq-dev/moq/pull/9686)),
  and returns `Retains::Wait` when `self.may_land(...)` holds on any open gap
  under `copy.end()` (`copy.rs:500-510`), on `places_raised`
  (`copy.rs:511-515`), on `unplaced_times` (`copy.rs:519-524`), on owed fills
  (`copy.rs:527-549`), or on `sub.has_unread_group` (`copy.rs:555-563`).
- `rs/moq-net/src/model/track/state.rs:4223-4244`: `TrackState::may_land` also
  clamps `grace` to `Duration::MAX` when `c.upstream.proven` is true
  (`state.rs:4231-4234`), so a silent lite-07 replaced route never folds its
  gaps until transport idle timeout closes it.
- `rs/moq-net/src/model/resume/reader.rs:1664-1748`: `Reader::accounts` and
  `Reader::ask` already ask the serving route for open keys below its resume
  point. As `Reader::ask` (`reader.rs:1714-1717`) documents, a skip or a fill
  that gives a key up accounts for it, while a group or a drop leaves it owed.

### Approach (repro-first)

1. **Reproduce and diagnose after `#13345`**: write a simulated-time
   (`kio::clock::sim`) repro with two same-identity publisher sessions feeding
   a relay where the first session goes silent mid-group (no close frame) and
   the second session sends the rest of the track and finishes it. Re-measure
   after merged
   [moq-dev/moq#13345](https://github.com/moq-dev/moq/pull/13345) and log which
   `Retains::Wait` branch in `Copy::retains` (or a rival cause, such as the new
   route withdrawing before finish) holds `poll_end`, along with which keys are
   still open and what verdict the serving route has for them.
2. **Settle open keys on the serving route**: once the serving route has
   finished (or drained cleanly) while a replaced copy still holds
   `Retains::Wait`, ask the serving route to account for the open keys under
   the replaced copy's cap so its delivered groups and authoritative skips
   (`SUBSCRIBE_SKIP` and `GROUP_END` spans, which prove no route can produce
   those keys) settle them without a fixed grace timer. Do not let a non-skip
   drop from the serving route settle a key that a live replaced route may
   still deliver: a serving route lacking a group proves nothing about a live
   old route that holds it, so leaving non-skip drops owed preserves the live
   old route's late group instead of silently losing it. Keep waiting whenever
   any open key remains unsettled by delivered groups or skips.
3. **Check coordination with adjacent `resume/reader.rs` work**: note open
   draft [moq-dev/moq#13184](https://github.com/moq-dev/moq/pull/13184) and
   [moq-dev/moq#13487](https://github.com/moq-dev/moq/pull/13487) (a finished
   track's failed recovery ends its reader with an error), both touching
   `Reader::poll_end`.

### Verification

- Simulated-time tests in `rs/moq-net`:
  - Silent old route mid-group no longer delays track finish once the
    replacement route finishes and accounts for every missing key.
  - Late group from a live (non-silent) old route still arrives and is not
    dropped when only the old route holds it.
  - Replacement route withdrawing before finish still orders cleanly without
    prematurely ending the track or dropping owed groups.
  - Confirm the new repro test fails before the fix and passes after.
- TLA+ model checks: run both `verify-resume`
  (`rs/moq-net/verify/resume/ResumeReader.tla`) and `verify-failover`
  (`rs/moq-net/verify/failover/FailoverChain.tla`), updating their specs and
  invariants if `poll_end`, `let_go`, or `Copy::retains` transitions change.

Public API: none. Wire: none.

## Closes

- [#13385](https://github.com/moq-dev/moq/issues/13385)

## Related

- [moq-dev/moq#9686](https://github.com/moq-dev/moq/pull/9686) - culprit PR that made proven lite-07 copies wait with `Duration::MAX`
- [moq-dev/moq#13345](https://github.com/moq-dev/moq/pull/13345) - merged fix taking back reopened ranges from replaced copies (re-measure after this)
- [moq-dev/moq#13184](https://github.com/moq-dev/moq/pull/13184) - open draft PR touching `rs/moq-net/src/model/resume/reader.rs` for ordered-reader session loss
- [moq-dev/moq#13487](https://github.com/moq-dev/moq/pull/13487) - ends a finished track's reader with an error when owed history cannot be recovered, touching `Reader::poll_end`
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - why hand-written `js/net` is skipped
