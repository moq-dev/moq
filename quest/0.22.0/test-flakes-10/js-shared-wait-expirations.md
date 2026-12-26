# [S] Keep the shared-wait expirations property under Bun's budget

## Goal

`a shared wait gives a group up exactly when judging it on every change does` in `js/net/src/expirations.test.ts:192-201` keeps its differential coverage of shared and per-verdict waits while using substantially less deterministic generator work than the current 400 cases of 20 to 50 turns, so the Bun shard stays comfortably below its 5 s limit under load.

Non-goals: raising Bun's 5 s timeout; adding retries; deleting the differential assertion or an operation family; weakening expiry behavior; changing public APIs or wire behavior.

## Plan

Imported 2026-12-26 from [moq-dev/moq#14271](https://github.com/moq-dev/moq/issues/14271). It follows [moq-dev/moq#14233](https://github.com/moq-dev/moq/pull/14233), which reduced redundant work in five neighboring property and simulation tests but did not change this one.

### Code context

- `js/net/src/expirations.test.ts:187-190` generates the timescale and max-age dimensions. The timescale deliberately repeats `Timescale.MILLI` to weight the scaled path, while `max` covers zero, short, medium, long, and unbounded budgets.
- `js/net/src/expirations.test.ts:17-34` defines the complete operation set. It covers landing, writing, ending, aborting, skipping, parking and unparking, taking, time advancement, range updates, caps, and close.
- `js/net/src/expirations.test.ts:37-181` runs the same generated turns through `Waits`' shared stale wakeup and a scratch implementation that subscribes to every changing verdict, then compares their given-up sets after every turn.
- `js/net/src/expirations.test.ts:194-200` currently creates 400 seeded cases, each with 20 to 50 turns and up to three operations per turn. Issue #14271 measured about 3.5 s of CPU for this test alone against Bun's 5 s deadline.

### Approach

1. **Measure the current deterministic work**: run the focused Bun test with seed `0x6578_7069`, recording user CPU, wall time, and the generated turn and operation totals. Confirm that the failure is cost rather than a property failure and that the current head still needs the trim.
2. **Trim redundant generated steps while retaining the oracle**: keep both `Waits` implementations, the per-turn equality assertion, every `op` alternative, and the existing three-operation turn bound so same-turn changes can still arrive in all relevant orders. Reduce the random workload to an initial 200 seeded runs of 12 to 32 turns, then add fixed `examples` for the long and rare transitions that the shorter random sequences must still exercise, including advancing past `DEFAULT_EXPIRY`, parking and unparking fetched and unfetched groups, range updates and caps, abort or skip, and close after a pending wait. Keep the existing `info`, `max`, and seed choices unchanged.
3. **Prove the trim preserves behavior**: use mutation checks against the shared-wait implementation and the scratch implementation so each retained operation family still catches a wrong wakeup, missed expiry, or premature give-up. Run the focused property test repeatedly without retries in the test itself and record before and after CPU and wall measurements, with that individual test staying comfortably below Bun's 5 s timeout in the normal shard.

Public API: none. Wire: none.

## Closes

- [#14271](https://github.com/moq-dev/moq/issues/14271)
