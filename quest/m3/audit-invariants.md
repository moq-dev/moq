# [L] Audit invariants

## Goal

The invariants that matter most, ranked by violation cost (incorrect charges, unauthorized access, data loss), are stated (what must hold, where code relies on it, what breaks if false) and verified. Look for assumptions in comments and names, check-then-write races, retried or replayed writes, concurrent writers, cross-component value agreement, persisted state transitions, and arithmetic on peer input. Verify each by noting what prevents violations, property-testing pure functions, running and updating existing model checkers (recording the checked commit), or exercising controlled event sequences; show each new model or property fails on a scratch broken variant before trusting it, and replay every counterexample against real code. Query deployed data only via an authorized read-only method in this Plan, reporting sanitized queries and counts. Preserve minimal failing inputs as regression tests or fix quests, and record coverage, gaps, and tooling follow-ups with their cost. Run per [Recurring audits](/quest/README.md).

## Plan

Baseline for the 2026-12-06 audit:
[`120f7df34c`](https://github.com/moq-dev/moq/commit/120f7df34c4d34acdd1d4b885c1375e2fa835829).
The [audit PR](https://github.com/moq-dev/moq/pull/10857) records which checks
ran and what they cover.

- Start with the relay tenant matrix and the auth session-limit tests. Check
  Linux io_uring coverage separately from the shared Tokio listener and HTTP.
- Use archive fixtures to exercise restarts between object writes, track end
  writes, and the broadcast completion marker. The baseline used local stores
  and fixtures. Sample deployed archives once the
  [test archive and read-only credential](https://github.com/moq-dev/moq/issues/10912)
  exist: one sealed test recording per backend in one region, read with object
  LIST and GET only through the archive consumer, reporting aggregate results.
- Compare stale copy recovery and live subscription settlement with the
  current code before relying on the standalone models. The baseline exercised
  `StaleRecover.cfg`, `SubscribeAccountingCutGroupEnd.cfg`, and
  `ReceiveCredit.cfg`. Check the code-level replacements in the
  [formal invariants epic](/quest/m3/formal-invariants/README.md) first.

## Role

- advice

## Scheduled

- 2026-12-13 - one week after the 2026-12-06 run

## Required

- [Release cut](/quest/m3/release/cut.md) - the release in flight ships before this run starts
