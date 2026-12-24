# [M] Speed up exhaustive kixel-net and moq-net model searches

## Goal

The four `kixel-net` route-copy searches (`rs/kixel-net/src/route/relay/tests/copies.rs`) and the two `moq-net` searches (`lite::subscriber::tests::relay_model::relay_settles_every_reader` and `lite::publisher::accounting_model::every_start_settles_once_behind_unacknowledged_fins`) finish well inside nextest's 60 s kill limit (and without a 30 s `SLOW` mark), with state and step counts unchanged.

Non-goals: raising `.config/nextest.toml`'s timeout (60 s is also a firm limit under strict Vango); silently weakening the merge gate by moving full graphs to nightly without maintainer approval; changing public APIs or wire behavior.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13553](https://github.com/moq-dev/moq/issues/13553). Follows the single-pass pattern from [moq-dev/moq#13552](https://github.com/moq-dev/moq/pull/13552) (`rs/moq-net/src/model/resume/test/stale_model.rs`).

### Code context

- `.config/nextest.toml` enforces `slow-timeout = { period = "30s", terminate-after = 2 }` (30 s `SLOW`, 60 s kill). Running close to 60 s lets host load fail unrelated branches.
- `rs/kixel-net/src/route/relay/tests/copies.rs:336-351`: `search(cast)` (called by the four cases at lines `354-405`: `every_order_of_a_replacement_keeps_what_each_session_filed`, `every_order_of_ends_holds_back_only_their_copies`, `every_order_of_a_claim_that_came_back_keeps_the_clients`, and `every_order_of_copies_keeps_what_their_announcer_holds`) traverses the state graph twice: first `klaw::checker(init.clone()).find(...)` to prove non-vacuity, then `klaw::checker(init).check()`.
- `rs/moq-net/src/lite/subscriber/tests/relay_model.rs:299-313`: `relay_settles_every_reader` runs `klaw::checker(Relay::default()).live(...)` followed by three separate `find(...)` traversals for its three reachability witnesses (four total passes).
- `rs/moq-net/src/lite/publisher/accounting_model.rs:775-785`: `every_start_settles_once_behind_unacknowledged_fins` runs two full `klaw::history` searches back-to-back (`plain: false` and `plain: true`) in one test, unlike the split pair immediately above it (`every_start_settles_once` and `every_start_settles_once_over_plain_resets`).

### Approach

1. **Merge redundant passes and split sequential searches first**:
   - In `rs/kixel-net/src/route/relay/tests/copies.rs`, record the held/unheld witness during the single `check()` pass (via `RefCell` tracking inside canonicalization or state observation, as in `#13552`), removing the separate `find()` pass.
   - In `rs/moq-net/src/lite/subscriber/tests/relay_model.rs`, track all three reachability witnesses during the single `live()` pass instead of running three extra `find()` passes.
   - In `rs/moq-net/src/lite/publisher/accounting_model.rs`, split `every_start_settles_once_behind_unacknowledged_fins` into two separate `#[test]` functions (`plain: false` and `plain: true`) so each finishes in half the wall time and runs in parallel under nextest.
2. **Profile remaining hotspots**:
   - Record before/after wall times alongside state and step counts for all six tests to prove coverage is unchanged.
   - Profile any search that still approaches the 30 s `SLOW` mark (allocations/cloning inside `step`/`replay`, hashing/canonicalization, redundant setup) and optimize its hot path without shrinking the explored graph.
3. **Escalation fallback only if speedups are insufficient**:
   - Do not silently move full graphs to the nightly ignored lane (`rs/justfile:589`, run via `.github/workflows/suite-tests.yml:79`). If a graph still cannot clear the 60 s limit with comfortable margin after profiling and structural optimization, stop and ask the maintainer in PR `## Waiting` with measured timings.

Public API: none. Wire: none.

## Closes

- [#13553](https://github.com/moq-dev/moq/issues/13553)

## Related

- [Rust tests pass under strict Vango](/quest/0.24/strict-tests/README.md) - establishes 60 s as a firm limit for every default Rust test
