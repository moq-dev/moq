# [S] Fix lite publisher lost wakeup on front_untells_copy (seed 272207215)

## Goal

Diagnose and fix the root-cause lost wakeup in `rs/moq-net/src/lite/publisher/` (`run.rs:1262` / `serve_group.rs`) triggered by `vectors/cache-oracle/cases/front_untells_copy.json` under `KIO_SIM_SEED=272207215 KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random`, and add a fixed-seed regression check so Nightly `test/cache-oracle.sh` and local/merge-gate checks keep this schedule green.

Non-goals: disabling or relaxing `KIO_SIM_PROBE=1`, excluding seed `272207215` or `front_untells_copy`, adding timeouts, retries, or flaky labels, or leaving Nightly/Weekly `release-gate` sim suites red until legacy `lite::publisher` is deleted in [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md).

## Plan

Decided 2026-12-28 (`/quest-import` triage of `#14882`, following the 2026-12-28 maintainer placement precedent in [rs-sweep-moq-net-failures.md](/quest/0.22.0/rs-sweep-moq-net-failures.md)): ✅ fix in `quest/0.22.0/` rather than leaving Nightly/Weekly `release-gate` sim suites exposed until `0.23` cutover, as a separate quest from [rs-sweep-moq-net-failures.md](/quest/0.22.0/rs-sweep-moq-net-failures.md) (already owned by open PR `#14877`) and without blocking emergency `release` patch/backport cuts in `quest/0/` (rejected: folding into `cutover-rs.md`, folding into claimed `rs-sweep-moq-net-failures.md`, or filing in `quest/0/`).

### Milestone placement (`0.22.0` rather than `0`)

`test/cache-oracle.sh` is listed as a release-check suite in [release-checks.md](/quest/0.24/release-checks.md#L31). However, per `#14882`, seed `272207215` was discovered during a local 60-seed random-schedule sweep while testing PR `#14878` (1 of 60 random seeds failed; 59 passed), not by a Nightly batch or release-check alert. Under [quest/README.md](/quest/README.md) (`0` holds failures found by a release check or Nightly batch in a release-check suite) and the 2026-12-28 maintainer placement precedent in [rs-sweep-moq-net-failures.md](/quest/0.22.0/rs-sweep-moq-net-failures.md), this locally discovered failure belongs in `quest/0.22.0/` so it runs immediately after `quest/0/` without blocking emergency `release` backports; promote this quest to `quest/0/` if a release check or Nightly alert fails on it.

### Failing symptom & scope

Reproducing on `main` (distinct from `#14658`'s fixed eviction-deadline wakeup under seed `1759502628` and `#14712`'s broader sweep):

- Case: `vectors/cache-oracle/cases/front_untells_copy.json` replayed by `rs/moq-net/tests/integration/cache_oracle/found_bugs_stay_fixed.rs` (also run by Nightly `test/cache-oracle.sh:24-28` under a fresh random seed each run).
- Panic (3/3 release runs under seed `272207215`):
  `lost wakeup: the task spawned at rs/moq-net/tests/integration/support/harness.rs:27:22, in its kio::Tasks child in slot 2 pushed at rs/moq-net/src/lite/publisher/run.rs:1262:35, made progress when polled again at a stall, though nothing woke it`

### Steps

1. **Reproduce & trace the stall**:
   - Run the exact failing command in release (and check debug) to capture the poll/stall trace for the `kio::Tasks` child (`Box<GroupServe>`) pushed into `self.children` at `rs/moq-net/src/lite/publisher/run.rs:1250-1265` (`poll_step`) from the driver task spawned at `rs/moq-net/tests/integration/support/harness.rs:24-31`.
   - Identify which `GroupServe` state and branch made progress on the probe poll without having been woken.
2. **Audit waiter registration & notification paths around `run.rs:1262` and `serve_group.rs`**:
   - Trace `rs/moq-net/src/lite/publisher/serve_group.rs` (`poll_open`, `poll_serve`, `poll_serving`, `poll_closing`, `poll_given_up` `:110-124`, `poll_stop` `:126-138`, `poll_spare`, `poll_steer`/`poll_policy`) and `rs/moq-net/src/lite/publisher/run.rs:1232-1285` (`self.children.poll(waiter)`, `self.children.push(opening)`, `Idle::disarm`, claim unwanted, range stops, reader leave/FIN, cache eviction/expiry, and track/group waiters).
   - Compare against `#14658`'s eviction-deadline wakeup fix and locate the exact state transition where `GroupServe` returns `Poll::Pending` without registering `waiter` on a signal that later mutates, or where a mutation fails to notify the waiter registered by slot 2.
3. **Fix the root cause (and check `js/net`)**:
   - Fix the missing waiter registration or missed wake at its root cause without introducing unconditional self-wakes or weakening `KIO_SIM_PROBE=1` invariants.
   - Check whether `js/net` shares the affected track/group/eviction logic (per `AGENTS.md` cross-package sync) and mirror the fix there if applicable.
4. **Add fixed-seed regression coverage**:
   - Add seed `272207215` to the fixed replay loop in `test/cache-oracle.sh:24-28` alongside `206` and `1759502628`.
   - Add a minimized deterministic regression test in `rs/moq-net` exercising the exact lost-wakeup interleaving (plus a concurrent/no-op control) under `KIO_SIM_PROBE=1`, and verify `front_untells_copy` passes under seed `272207215` in both release and debug builds and across `random` and `pct` schedules.

### Verification

- Exact reproduction command (must pass):
  `KIO_SIM_SEED=272207215 KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random just rs test -p moq-net --release --test integration -E 'test(/^cache_oracle::found_bugs_stay_fixed::/)'`
- Also verify debug mode (`just rs test -p moq-net --test integration -E 'test(/^cache_oracle::found_bugs_stay_fixed::/)'` with `KIO_SIM_SEED=272207215 KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random` and `KIO_SIM_SCHEDULE=pct`), `just rs test -p moq-net --lib --test integration`, `just js fast net` (if `js/net` changes), and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14882](https://github.com/moq-dev/moq/issues/14882)

## Related

- [Fix moq-net rs sweep lost wakeups and history_after_live failures](/quest/0.22.0/rs-sweep-moq-net-failures.md) - same legacy `lite::publisher` wakeup area; already owned by open PR `#14877`
