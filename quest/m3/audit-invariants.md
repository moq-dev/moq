# [L] Audit invariants

## Goal

Run the `invariants` audit: `quest audit invariants` prints what it checks, what each finding becomes, and how to plan its next run.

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

## Audit

- invariants

## Scheduled

- 2026-12-13 - one week after the 2026-12-06 run

## Required

- [Release cut](/quest/m3/release/cut.md) - the release in flight ships before this run starts
