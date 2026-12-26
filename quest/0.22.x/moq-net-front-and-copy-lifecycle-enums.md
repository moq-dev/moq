# [M] Collapse moq-net Front and resume::Copy parallel lifecycle flags into state enums

## Goal

Model the lifecycles of `moq-net`'s internal `Front` (`rs/moq-net/src/model/front.rs`) and `resume::Copy` (`rs/moq-net/src/model/resume/copy.rs`) as explicit state enums whose variants carry their phase-only data, making impossible flag combinations unrepresentable and matching `REVIEW.md -> State`.

Non-goals: any public API or wire change (`just api-diff --deny` passes); changing multi-hop failover semantics or TLA+ protocol invariants; modifying route-table selection (`quest/0.24/route-forward-states.md` and `quest/0.24/perf/unified-route-table-spike.md` cover routing layers separately).

## Plan

Both `Front` and `resume::Copy` live on `moq-net`'s failover hot path and currently encode overlapping lifecycle states across scattered booleans, `Option`s, and a double-`Option` (`Option<Option<u64>>`). Every state transition has to remember to clear or guard sibling fields manually (for example clearing `serving_closing` when `serving` changes, clearing `retiring` when transitioning to `ended`, or ensuring `Serving` copies never hold `until`, `cap`, `since`, or `drains`).

1. **Collapse `Front` lifecycle & standby state** (`rs/moq-net/src/model/front.rs:320-370` and callers across `front.rs`):
   - Replace `serving: Option<(u64, Candidate)>` + `serving_closing: bool` (`front.rs:322-325`) with `serving: Option<Serving>` where `struct Serving { source: u64, candidate: Candidate, closing: bool }`. Dropping or replacing `serving` resets `closing` automatically and prevents `serving_closing == true` with `serving == None`.
   - Replace the three parallel lifecycle booleans `held: bool`, `retiring: bool`, `ended: bool` (`front.rs:355-358`) with one `enum Phase { Active { held: bool }, Retiring, Ended }`. This eliminates manual `self.retiring = false` resets on end/re-hold and turns scattered `!self.ended && !self.retiring` checks into exhaustive `match self.phase`.
   - Bundle the four standby-only fields `standby: bool`, `alternates: Vec<Candidate>`, `held_alternates: BTreeMap<u64, Alternate>`, and `uses: BTreeMap<u64, usize>` (`front.rs:361-369`) into `standby: Option<Standby>`, so non-standby fronts hold zero standby collections and every standby method guards on `let Some(standby) = &mut self.standby`.
2. **Collapse `resume::Copy` role & cap state** (`rs/moq-net/src/model/resume/copy.rs:36-93` and callers across `rs/moq-net/src/model/resume/`):
   - Replace the seven parallel role/cap fields (`backfill: bool`, `fills: bool`, `replaced: bool`, `until: Option<Option<u64>>`, `cap: Option<Position>`, `since: Option<Instant>`, `drains: BTreeSet<u64>` at `copy.rs:49-90`) with one `enum Role`:
     - `Role::Serving` — active primary copy; carries no cap, drain set, or expiry timer.
     - `Role::Replaced { until: Option<u64>, cap: Option<Position>, since: Option<Instant>, drains: BTreeSet<u64> }` — superseded copy capped at the replacement's resume boundary (`until: Option<u64>` directly replaces `Option<Option<u64>>`, where `None` means the replacement started past all groups or open-ended, and `Some(g)` is the exact boundary).
     - `Role::Backfill { until: Option<u64>, from_time: bool, since: Instant }` — gap/time-start backfill copy (`from_time` replaces the `backfill: bool` distinction when `fills == true`, and `since` is non-optional because a backfill always starts its budget when asked).
   - Remove the double-`Option` `until: Option<Option<u64>>` and any defensive branches guarding impossible combinations (`replaced && fills`, `Serving` with `drains`, `Backfill` with `cap`). Keep `Copy::role` transition methods (`replace(...)`, `backfill(...)`) encapsulating each state transition cleanly.

Verify:

- All `moq-net` unit and integration tests (including failover, standby, resume, and backfill suites) pass unchanged.
- Run the failover TLA+ check (`verify-failover` skill) if any transition guard changes order, confirming exact behavioral equivalence.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Related

- [Track route forwarding states explicitly](/quest/0.24/route-forward-states.md) - complementary state-enum work in the routing layer
- [Hold moq-mux Producer group state in one phase enum](/quest/0.22.x/mux-producer-phase-enum.md) - parallel `REVIEW.md -> State` lifecycle cleanup in `moq-mux`
