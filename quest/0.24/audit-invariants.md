# [L] Audit invariants

## Goal

The invariants that matter most, ranked by violation cost (incorrect charges, unauthorized access, data loss), are stated (what must hold, where code relies on it, what breaks if false) and verified. Look for assumptions in comments and names, check-then-write races, retried or replayed writes, concurrent writers, cross-component value agreement, persisted state transitions, and arithmetic on peer input. Verify each by noting what prevents violations, property-testing pure functions, running and updating existing model checkers (recording the checked commit), or exercising controlled event sequences; show each new model or property fails on a scratch broken variant before trusting it, and replay every counterexample against real code. Query deployed data only via an authorized read-only method in this Plan, reporting sanitized queries and counts. Preserve minimal failing inputs as regression tests or fix quests, and record coverage, gaps, and tooling follow-ups with their cost. Run per [Recurring audits](/quest/README.md).

## Plan

Use the [2026-12-14 baseline](https://github.com/moq-dev/moq/commit/dea8c7ae00424d5fe4c7cd378dc919d2521e60c6).
The [audit PR](https://github.com/moq-dev/moq/pull/11834) records the checks and their limits.

- Start with the relay tenant matrix and auth session limits. Run with
  `CI_STRICT=1` on Linux so an unsupported io_uring worker fails the test.
  Verify the io_uring, shared Tokio and HTTP cases each ran.
- Compare the two relays' egress and ingress counters on a finished group.
  Check `moq-stats` replay and reset accounting on both sides of the reconnect
  grace period. After grace, a returning node with intact counters can count
  earlier traffic twice.
- Exercise archive restarts between media objects, track `end` writes and the
  broadcast `.end`. Replay the stored frames and exclusive end. A re-added
  track must retain its identity's published content and any declared end
  ([prior exclusion](https://github.com/moq-dev/moq/issues/10859)).
  Use local fixtures until the [sealed test recording and read-only credential](https://github.com/moq-dev/moq/issues/10912)
  are documented here. Then sample one sealed test recording per backend in
  one region through the archive consumer with object LIST and GET only.
  Report aggregate results only.
- Check the [formal invariants epic](/quest/0.22.0/formal-invariants/README.md)
  for code-level `klaw` replacements first. Compare stale-copy recovery, live
  subscription settlement and receive credit with current Rust before relying
  on any remaining standalone models. The baseline used `StaleRecover.cfg`,
  `SubscribeAccountingCutGroupEnd.cfg` and `ReceiveCredit.cfg`, which now run in
  Rust as `moq-net`'s `stale_model` and `accounting_model` and
  [kuic's receive-credit graph](/rs/kuic/src/connection/streams/lease/model.rs). Check range
  coverage and caps, a reset cutting only the group end, and release of
  evicted bytes against the implementation.

## Role

- advice

## Scheduled

- 2026-12-21 - one week after the 2026-12-14 run

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run in the next release cycle
