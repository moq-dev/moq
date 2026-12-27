# [S] Remember ends that recently refused a Kixel datagram dial with NO_CAPACITY

## Goal

Use the datagram switch's existing `Loads` table to remember which ends refused a 1:1 flow with `RefuseCode::NO_CAPACITY`. For both local and relayed dials, rank those ends last among tied routes for `FULL` (10 seconds). Clear a mark on acceptance, the last drop of an accepted flow, expiry, or a claim change.

A refusal still ends that dial (`doc/bin/relay/cluster.md:107`). Only later unnamed dials use the ranking.

- A named dial still targets its `Identity`, and if all candidates are marked, all remain eligible.
- Stream and datagram switches keep separate tables.
- Preserve the wire format and public API.

## Plan

Imported 2026-12-27 from [#14426](https://github.com/moq-dev/moq/issues/14426). Reuse the stream switch's refusal memory from [PR #14410](https://github.com/moq-dev/moq/pull/14410) (`0f70bfe848`). [PR #14390](https://github.com/moq-dev/moq/pull/14390) (`1b22f1a77c`) and [PR #14439](https://github.com/moq-dev/moq/pull/14439) (`b46bba7b16`) have both merged into `main`. Neither changed the datagram switch or `stream/switch.rs`.

✅ Decided 2026-12-27 by maintainer-delegated `/quest-advice`. Handle `Verdict::Refused(RefuseCode::NO_CAPACITY)` in `Judge::settle`. Attach one `Load` to both flows in `Way::dial` and keep it attached when `Driver::place` hits outbound `Limits::flows`. Rank the blocked end last for `FULL` (`stream/switch.rs:278-285`), just as for a peer's inbound overflow. Detaching it as streams do would let every new unnamed dial pick the same idle end behind a saturated link. Datagrams have no same-dial `Retry` to bypass that link. A separate link table would duplicate capacity state.

### Root cause

Paths below are relative to `rs/kixel-net/src/`. In `datagram/switch.rs:216, 235, 340-367`, the switch already samples the claim generation and uses `Loads::pick` and `Loads::enter`. Three gaps keep refusals from influencing the next dial.

1. `Switch::new` (`datagram/switch.rs:228-237`) never registers a claim watcher, so withdrawals and changes cannot invalidate marks.
2. `Way::dial` (`datagram/switch.rs:393-429`) gives neither judge a load. The caller sets it only on the near flow after enqueueing. A full local backlog can refuse synchronously at `datagram/switch.rs:422-424`, and a dialer can hang up before a later refusal.
3. `Judge::settle` (`stream/switch.rs:126-136`) handles acceptance only. The refusal update lives in the stream retry helper (`stream/switch.rs:262-272`), which datagrams bypass at `datagram/switch.rs:131-134` and `datagram/driver.rs:519-522, 780-782`.

### Implementation

1. **Settle each verdict once in `stream/switch.rs`.**
   - Give `Judge` a `pub(crate) fn attach(&mut self, load: &Load)` that stores `load.downgrade()`, keeping `Loaded` private.
   - In `Judge::settle` (`:126-136`), lock `self.verdict` and return immediately if `said.is_some()`. While holding the lock, take the weak reference with `std::mem::take(&mut self.load)` and upgrade it. On `Verdict::Accepted`, call `load.accept()`. On `Verdict::Refused(RefuseCode::NO_CAPACITY)`, call `load.refuse()`, which marks only if `self.seen >= end.changed` (`:480-496`). Other verdicts leave marks alone.
   - Only then store `*said = Some(verdict)` and release the lock. `Loads` is a leaf lock (`:388-392`). This ordering ensures `Awaited` sees the update before it wakes and redials, and repeated settlement or `Judge::drop` (`:139-143`) cannot apply it again.
   - For streams, move the early refusal update in `refuse` (`:262-272`) into the `Some(retry)` + `NO_CAPACITY` branch. Take and upgrade `judge.load` there, mark that attempt, then call `retry.next(...)`. It either attaches a new load or settles with the old reference already cleared (`:309-326`). All final verdicts go through `settle`. Preserve `Call::overflow` detaching the load for a full stream link (`:248-255`).
   - Keep `Loaded::drop` (`:498-509`) unchanged. The last clone decrements the count and clears the mark only for an accepted flow.
2. **Attach the load before handing off either flow.**
   - In `datagram::Switch::new` (`datagram/switch.rs:228-237`), register a `node.watch` callback that calls `loads.change(changed.iter().map(|(_, identity)| identity))` as in `stream/switch.rs:704-707`.
   - Add `load: Option<Load>` to `Way::dial`. Pass `Some(load)` from `Switch::poll_dial` (`datagram/switch.rs:319-327`) and `Stage::Routing` (`datagram/driver.rs:444-462`). Remove both later `placed.flow.set_load` calls (`datagram/switch.rs:326-327`, `datagram/driver.rs:454-455`). Direct `Port::dial` (`datagram/switch.rs:458`) passes `None` because its peer chooses the route.
   - In `Way::dial` (`datagram/switch.rs:393-429`), make both halves of `pair` mutable. For `Some(load)`, run `judge.attach(&load);` then `flow.set_load(load.clone()); far.set_load(load);` before pushing to either `exit.calls` or the local queue. This mirrors `stream::Switch::poll_place` (`stream/switch.rs:846-850`). Both halves share one count (`datagram/flow.rs:155-157`). If the dialer drops the near `flow`, the `Call` or `Incoming` still holds `far` through settlement.
   - Check each path in `datagram/driver.rs` against that ownership.
     - `Stage::Reading` (`:429-443`, refusal at `:437`) and inbound `Driver::take` overflow (`:767-770`) precede routing, so there is no local load to mark.
     - `Stage::Asked` (`:463-480`) forwards a refusal at `:469` without retrying. A hangup can end its near flow while the answer is pending.
     - `Stage::Dialing` (`:504-531`) settles acceptance or the peer's refusal (`:519-522`), including peer overflow. Loss, hangup alone, and other refusal codes leave marks unchanged.
     - Outbound `Driver::place` overflow (`:780-782`) settles `NO_CAPACITY` with the load still attached.
   - Document the cooldown on `poll_route` and in `datagram/mod.rs`. Keep the single-offer rule in `doc/bin/relay/cluster.md:107`.

### Verification

- Use `Deadlines` and `kio::clock::Entered` in `rs/kixel-net/src/datagram/tests.rs` to test the following without host-clock sleeps.
  - Give `b` open flows while `a` has none. When `a` refuses the first unnamed dial with `NO_CAPACITY`, that dial fails without reaching `b`. Subsequent unnamed dials go to `b`.
  - A named dial (`Dial::with_identity`) still reaches marked `a`. A further capacity refusal refreshes the mark and acceptance clears it.
  - Check that closing the last half of an accepted flow clears a later mark, as do a claim change or withdrawal and expiry (`FULL - 1ns` stays marked, `FULL` expires). Prune entries once neither flow nor mark remains.
  - A hangup alone, another refusal code, or dropping a refused flow leaves a prior mark unchanged. Drop the dialer before the far side refuses `NO_CAPACITY` and verify the next dial still avoids that end. Check that a repeated settlement or judge drop cannot undo or extend the mark.
  - A stale refusal after a claim change (`seen < end.changed`) cannot mark the new claim or retain a withdrawn end.
  - Local backlog overflow (`Way::Here`, `PushError::Full`) marks the end immediately. When all tied ends are marked, an unnamed dial still reaches one.
  - Compare choices, marks and counts with a seeded model across these events, following `stream/switch/tests.rs:339-442`. Use the simulated clock's RNG or share the test-only seeding helper behind `stream::Switch::reseed` (`stream/switch.rs:719-723`).
- In `rs/kixel-net/tests/stream/datagrams.rs`, exercise the same behavior across relays.
  - Route through relay A to tied ends behind B and C. With C already carrying flows, verify that B's capacity refusal reaches the dialer once and later unnamed dials succeed on C. Check that a named dial still reaches B.
  - Exercise both outbound (`Driver::place`) and inbound (`Driver::take`) `Limits::flows` overflow, then verify recovery after claim change, acceptance or expiry.
- Run `rs/kixel-net/tests/stream/balancing.rs` and `rs/kixel-net/src/stream/switch/tests.rs`, including `a_full_link_marks_no_end`, to confirm stream retries still work.
- Run `just ci` (including `just api-diff --deny --changed=origin/main`).

Public API: none. Wire: none.

## Closes

- [#14426](https://github.com/moq-dev/moq/issues/14426)
