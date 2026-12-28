# [M] Fix Nightly cache_oracle warm-relay breaches on main

## Goal

Fix all three deterministic `cache_oracle` warm-relay breaches from Nightly run [52346473162](https://github.com/moq-dev/moq/actions/runs/52346473162) (`KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 MOQ_CACHE_SEED=651725875 MOQ_CACHE_CASES=3000`): `Rule::Ended`, `Rule::Old`, and `Rule::Cached`. Pin each with a minimized regression corpus vector in `vectors/cache-oracle/cases/`, keep Rust and `js/net` in sync where shared cache/copy logic changes, and confirm Nightly's `tests / Tests (seeds)` (`just test cache-oracle`) passes on `main`.

Non-goals: loosening oracle assertions, adding entries to `KNOWN`, or deferring Nightly seed fixes until `0.23/moq-net-redesign/cutover-rs.md`.

## Plan

Decided 2026-12-28 (maintainer, `/quest-import` triage of `#14825`): ✅ fix the 3 Nightly `tests / Tests (seeds)` `cache_oracle` warm-relay failures in `quest/0/` to keep Nightly green on `main` (rejected: folding `#14825` into `0.23/moq-net-redesign` and leaving Nightly seeds red until [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)).

### Nightly run `52346473162` breakdown

Of the 4 failed jobs in Nightly run [52346473162](https://github.com/moq-dev/moq/actions/runs/52346473162):

- `Features (crates)` and `Features (doc)` are already fixed on `main` by `#14826` (`de39434293`).
- `Tests (js)` failed ONLY on `player::long_gops`, tracked separately in [hls-long-gops-start-offset.md](/quest/0/hls-long-gops-start-offset.md) (`just js worklet-matrix` passed; its stderr lines were expected negative tests).
- `Tests (seeds)` failed on three deterministic warm-relay breaches at `rs/moq-net/tests/integration/cache_oracle/mod.rs:167` under `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 MOQ_CACHE_SEED=651725875 MOQ_CACHE_CASES=3000`:
  1. `a_cache_serves_nothing_past_its_max_age`: `Breach { rule: Ended, how: "read 1 at 16.001s through 1 relays ([Range { start: Oldest, end: Some(2000), ... }]): a warm relay ended None, but a cold one Some(Ok(()))" }`
  2. `a_racing_cache_stays_lawful`: `Breach { rule: Old, how: "read 2 Warm hop 0: gave up 0 past 200ms, which it never was" }` (overlaps `#14495`; keep `#14495` in `## Related` rather than hijacking its broader random-sweep tracking unless this fix proves `#14495` is fully resolved)
  3. `a_cache_changes_no_answer`: `Breach { rule: Cached, how: "read 1 at 6s through 1 relays (Fetch 0): a warm relay answered Said { groups: {}, end: None }, but a cold one Said { groups: {}, end: Some(Err(\"Stream(NotFound)\")) }" }` (runs under `script::quiet` at `rs/moq-net/tests/integration/cache_oracle/script.rs:232-247` with `Pace::Quiet` and `capacity: None`, where cold returns `NotFound` (`Rule::Cached`); distinct from `#14710`'s `script::racing` `capacity: Some(0)` `SUBSCRIBE_DROP(0..1)` -> late `Insert(0)` -> `Fetch 0` where cold returns group `0` (`Rule::Owed`)).

### Precedence with `#14710` (`cutover-rs.md`)

Keeping Nightly `tests / Tests (seeds)` green on `main` takes precedence here. This `quest/0/` blocker is explicitly authorized to patch legacy `rs/moq-net` (including `rs/moq-net/src/model/track/miss.rs`) as needed to fix breach 3 on `main`, even if breach 3 shares a code path in `miss.rs` with `#14710`. `#14710`'s separate `capacity = 0` late-`Insert` scenario remains owned by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) (with slim-oracle verification in [track-bridge-and-reader.md](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md)); if fixing breach 3 in `miss.rs` happens to resolve `#14710` too, note it in the fix PR while keeping `#14710` closed by `cutover-rs.md` (and verified in `0.23`).

### Steps

1. Reproduce all three breaches deterministically with `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 MOQ_CACHE_SEED=651725875 MOQ_CACHE_CASES=3000` (via `just test cache-oracle` or targeted `cache_oracle::a_*` invocations) and save each shrunk script under `vectors/cache-oracle/cases/`.
2. Trace and fix the root causes of the `Rule::Ended`, `Rule::Old`, and `Rule::Cached` warm-relay divergences in `rs/moq-net` (mirroring shared cache/copy fixes in `js/net` per `AGENTS.md`) without relaxing oracle checks or adding retries/sleeps.
3. Verify all new and existing `vectors/cache-oracle/cases/` scripts pass under default FIFO and under `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (seeds `206`, `1759502628`, and `651725875`).

### Verification

- `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 MOQ_CACHE_SEED=651725875 MOQ_CACHE_CASES=3000 just test cache-oracle` passes with zero breaches.
- `just rs fast moq-net 'test(cache_oracle)'`, `just js fast net` (if `js/net` changes), and `just ci` pass.

Public API: none. Wire: none.

## Closes

- [#14825](https://github.com/moq-dev/moq/issues/14825)

## Related

- [Fix moq-hls long_gops EXT-X-START offset on Linux arm64](/quest/0/hls-long-gops-start-offset.md) - sibling release-blocker from Nightly run 52346473162 `Tests (js)`
- [Shard slow cache_oracle and kixel-net fuzz tests](/quest/0.22.0/split-slow-cache-oracle-and-kixel-fuzz.md) - keeps `found_bugs_stay_fixed` well under nextest's 60 s kill limit as corpus vectors grow
- [#14495](https://github.com/moq-dev/moq/issues/14495) - overlaps the `a_racing_cache_stays_lawful` `Rule::Old` breach
- [#14710](https://github.com/moq-dev/moq/issues/14710) - resembles the `a_cache_changes_no_answer` `Rule::Cached` `Fetch 0` breach (owned by `/quest/0.23/moq-net-redesign/cutover-rs.md`)
