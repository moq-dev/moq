# [S] Bound concurrent unresolved FinishedServe time probes

## Goal

Prevent peer-supplied `Time` subscription starts on a finished track from
opening unbounded concurrent upstream `Recovery::probe` `SUBSCRIBE` streams in
`FinishedServe::probe` (`rs/moq-net/src/lite/subscriber/serve.rs`), capping
in-flight unresolved probes per finished track without letting already-placed
group downloads stall unrelated viewers' seeks.

Non-goals: changing wire protocols or `moq-net` public API; changing live-track
`miss.rs` per-reader allowance policy; duplicating `containing_received`'s
span-resolution logic inside `FinishedServe`.

## Plan

Decided 2026-12-25 (maintainer, Year-2 scaling audit planning): ✅ bound
concurrent unresolved `FinishedServe::probes` per finished track (matching
`AGENTS.md`'s peer-resource bounding rule) while letting `containing_received`
coalesce queued timestamps naturally as landed groups finish.

### Traced baseline

- `rs/moq-net/src/lite/subscriber/serve.rs:55-86`: `FinishedServe::probe`
  iterates over every timestamp in `self.asks` (whose own comment at line 56
  notes *"a copy's readers can wait on thousands"*) and immediately calls
  `self.probes.insert(time, Recovery::probe(serve, serving, time, self.priority))`
  with no upper bound on concurrent probes.
- `rs/moq-net/src/lite/subscriber/serve.rs:64-67`: `self.probes.retain(...)`
  keeps a probe in `self.probes` even after it has been placed
  (`self.placed.contains_key(&time)`) for as long as `probe.reading()` is true
  (the entire group download). Capping total `self.probes.len()` at a small
  number would therefore make unrelated viewers' seeks wait on slow in-flight
  group downloads.
- `rs/moq-net/src/model/track/state/readers.rs:43` (`containing_received`)
  already resolves queued `Time` starts locally once a finished group's
  `GROUP_END` span covers them, causing placed readers to drop out of
  `demand.asks` automatically.

### Approach

1. **Cap only unresolved (unplaced) probes per finished track**:
   - Define a documented constant `MAX_UNPLACED_PROBES` (well above normal
     concurrent seeks, e.g., 32) in `rs/moq-net/src/lite/subscriber/serve.rs`.
   - Count only probes in `self.probes` that have not yet landed placement
     (`!self.placed.contains_key(time)`) against `MAX_UNPLACED_PROBES`, so an
     already-placed probe finishing its group download never blocks another
     viewer's seek from starting.
   - Start new `Recovery::probe` entries for unplaced, unprobed timestamps in
     `self.asks` only while the unresolved probe count is below
     `MAX_UNPLACED_PROBES`.
2. **Re-read `asks` whenever a slot frees**:
   - Do not add a second span-resolution path inside `FinishedServe`. When an
     unresolved probe lands, fails, or is cancelled (or when `poll_subscription_changed`
     updates `self.asks`), re-check `self.asks`: any queued timestamps already
     placed locally by `containing_received` (`readers.rs:43`) or withdrawn by
     readers have already dropped out of `self.asks`, so only still-unresolved
     timestamps consume the freed slots.
3. **Verify**:
   - Add unit tests in `rs/moq-net/src/lite/subscriber/tests.rs` (or a sibling
     test module) verifying:
     - Queuing 100+ distinct `Time` starts on a finished track never exceeds
       `MAX_UNPLACED_PROBES` simultaneous unresolved upstream probes.
     - Already-placed probes still downloading slow groups do not block new
       unresolved seeks from starting immediately.
     - Multiple queued timestamps falling inside one landed group's `GROUP_END`
       span resolve via `containing_received` without opening extra upstream
       `SUBSCRIBE` streams once the first probe finishes.
     - Probe refusals, cancellations, and reader withdrawals cleanly advance
       the queued backlog without stranding remaining waiters.
   - Run `quest gate cargo test -p moq-net`.

Public API: none. Wire: none.

## Related

- [Prune TrackEntry::capped, cap moq-watch buffer bytes, and bound WEBSOCKET_WON](/quest/0.22.0/rust-bounded-state-leaks.md) - sibling `0.22.0` peer-resource bounding fix in `rs/moq-net`
