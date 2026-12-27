# [S] Fix publisher track-run lost wakeup at zero cache capacity

## Goal

Eliminate the lost wakeup in `rs/moq-net/src/lite/publisher/run.rs` triggered at
`capacity = 0` (sub-case 4 of [#14365](https://github.com/moq-dev/moq/issues/14365)),
where a task pushed into `self.children` makes progress when re-polled even
though nothing woke it. Pin sub-case 4's shrunk script under
`vectors/cache-oracle/cases/` with no `KNOWN` entry and verify it passes under
`KIO_SIM_SEED=1759502628 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`.

Boundaries and non-goals: sub-cases 1–3 of
[#14365](https://github.com/moq-dev/moq/issues/14365) live in
[/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-empty-cache-hangs.md](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-empty-cache-hangs.md),
and the epic README closes [#14365](https://github.com/moq-dev/moq/issues/14365)
once all four vectors pass together. No public API or wire-format changes
(`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes).

## Plan

### Root-cause investigation (`origin/main`)

Under `KIO_SIM_SEED=1759502628 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`, the
simulator panics with `lost wakeup:` (`Rule::Woken`) for a task pushed in
`rs/moq-net/src/lite/publisher/run.rs` at `capacity = 0`.

Inspect these verified code sites on `origin/main`:

- `rs/moq-net/src/lite/publisher/run.rs:1230-1270` (`TrackRun::poll_step`):
  `self.opening` is polled at `:1242-1246`, disarms `self.idle` at `:1249`,
  pushes the opened `Box<GroupServe>` into `self.children` (`kio::Tasks`) at
  `:1254`, and immediately calls `self.children.poll(waiter)` at `:1256`, then
  checks `self.children.len() < running` at `:1264-1266` to disarm `self.idle`.
  Verify both:
  1. Whether `GroupServe::poll` (`rs/moq-net/src/lite/publisher/serve_group.rs:1016-1025`)
     and `GroupServe::poll_serve` (`serve_group.rs:720-1010`) return
     `Poll::Pending` without registering `waiter` on an eviction/expiry/frame/
     spare/stops wait when a group is immediately evicted under `capacity = 0`.
  2. Whether `TrackRun::poll_step` / `Idle::parked` (`run.rs:1355-1362`) misses
     an `Idle::disarm` or skips polling `self.children` / track wakes when a
     child finishes or fails during `:1254-1266`.

### Shrunk script to pin under `vectors/cache-oracle/cases/`

Pin sub-case 4 from [#14365](https://github.com/moq-dev/moq/issues/14365) as its
own JSON file under `vectors/cache-oracle/cases/` with no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`:

```json
{"pace":{"Racing":{"secs":0,"nanos":31000000}},"relays":1,"latency":{"secs":0,"nanos":15000000},"max_age":{"secs":1,"nanos":0},"capacity":0,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":10,"past":0},"priority":0}}}},{"Update":{"read":0,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}},{"Read":{"hop":0,"read":{"Range":{"start":null,"end":{"group":3,"past":0},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":11,"past":0},"priority":0}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}}]}
```

### Rust and JavaScript parity

`js/net/src/cache-oracle.replay.test.ts:1-2` omits `relays` and `capacity`, so
replaying the vector there only covers the viewer side. Inspect
`js/net/src/track.ts` and `js/net/src/lite/publisher.ts` directly. JS uses
Promises and signals rather than `kio::Waiter` / `Idle`, so the lost-wakeup
mechanism itself is likely Rust-only, but verify whether JS has any analogous
stalled wait or missed signal on this path and sync both sides per `AGENTS.md`
if it does.

### Verification

- Update `found_bugs_stay_fixed` in
  `rs/moq-net/tests/integration/cache_oracle/mod.rs:241-256` (if not already
  updated by a sibling quest) so it passes `env("KIO_SIM_SEED", SEED)` instead
  of hardcoding `SEED` (and treats a set `KIO_SIM_SEED` as non-default so
  FIFO/seed-6 `KNOWN` expectations stay scoped to default runs). Otherwise
  `Replay::run` overwrites `KIO_SIM_SEED` with `6` and never exercises seed
  `1759502628`.
- Confirm the pinned vector panics with `lost wakeup:` (`Rule::Woken`) before
  the fix under `KIO_SIM_SEED=1759502628 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`
  and passes after the fix under both probe and default schedules:
  - `KIO_SIM_SEED=1759502628 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add a focused Rust regression test that runs in normal `just ci` with an
  explicit wake/probe assertion (e.g., manual `kio::Waiter` wake check proving
  the waiter is woken on the state transition rather than relying on a later
  unrelated poll), since CI runs `found_bugs_stay_fixed` only under default
  FIFO/seed-6 without `KIO_SIM_PROBE`.
- Run `just js fast net cache-oracle.replay`, `just ci`, and
  `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Related

- [#14365](https://github.com/moq-dev/moq/issues/14365) - sub-case 4 (lost wakeup in `lite/publisher/run.rs`; closed by epic README once all four vectors pass)
- [/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-empty-cache-hangs.md](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-empty-cache-hangs.md) - sub-cases 1–3 of [#14365](https://github.com/moq-dev/moq/issues/14365)
