# [M] Fix moq-lite-07 ordered reader stall in fault schedule seed 13 case 335

## Goal

Fault seed 13, case 335 passes, with the root cause covered by a small deterministic test.

Non-goals: adding the failure to `KNOWN` in `rs/moq-relay/tests/integration/fault_schedules.rs`, loosening `LATE` or recovery budgets, or masking the stall with retries or timeouts.

## Plan

Decided 2026-12-24 (`/quest-import` triage of [#13533](https://github.com/moq-dev/moq/issues/13533)): ✅ fix the reproducible `moq-lite-07` ordered-reader stall on `main` now rather than deferring.

### Reproduction

- Run `MOQ_FAULT_SEED=13 MOQ_FAULT_CASE=335 MOQ_FAULT_CASES=1 just test fault-schedules` (or with `MOQ_FAULT_MESH=moq-lite-07 RUST_LOG=faults,moq_relay=debug` for the full event trace).
- On `main`, the case fails reproducibly on `moq-lite-07` (and passes on `kixel-00-wip`): an ordered reader receives a group ~2.6 s late only when the track ends, tripping the timeliness check in `rs/moq-relay/tests/integration/fault_schedules/ledger.rs`.
- `KNOWN` in `rs/moq-relay/tests/integration/fault_schedules.rs:103` lists only the three-relay routing loop ([#13406](https://github.com/moq-dev/moq/issues/13406)), so this failure is unmasked.

### Implementation

1. **Diagnose the minimized fault schedule**:
   - Inspect the minimized schedule and `RUST_LOG=faults,moq_relay=debug` log from seed 13 case 335 on `moq-lite-07`, contrasting it with `kixel-00-wip` on the same case.
   - Trace why the ordered reader blocks on a missing group/skip until track finish (likely a `moq-lite-07` route/front switch, resume/backfill boundary, missing `SUBSCRIBE_SKIP`, or cached gap interaction in `rs/moq-net` or `rs/moq-relay`).
2. **Fix the root cause**:
   - Fix the underlying bug in `rs/moq-net` / `rs/moq-relay` without adding a `KNOWN` entry or weakening any invariant in `fault_schedules`.
   - If the fix changes shared `moq-lite-07` track/resume/subscriber behavior, mirror the fix and test in `js/net` per Cross-Package Sync.
   - If the fix modifies front switching, resume/backfill, mid-read recovery, or copy retention in `rs/moq-net`, run the matching TLA+ verification skill (`verify-failover` and/or `verify-resume`).
3. **Deterministic test and verification**:
   - Add a small deterministic test (mock transport / simulated clock in `rs/moq-net` or `rs/moq-relay`) reproducing the exact failure sequence without needing the full random cluster sweep.
   - Verify `MOQ_FAULT_SEED=13 MOQ_FAULT_CASE=335 MOQ_FAULT_CASES=1 just test fault-schedules` passes on both `moq-lite-07` and `kixel-00-wip`, and run `just check` (plus `just test interop --all` if wire/protocol handling changed).

Public API: none. Wire: none.

## Closes

- [#13533](https://github.com/moq-dev/moq/issues/13533)
