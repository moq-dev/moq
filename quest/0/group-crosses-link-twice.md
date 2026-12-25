# [M] Prevent a group from crossing a relay link twice on simultaneous relay deaths

## Goal

Keep `route_audit`'s "no group crosses a link twice" invariant absolute across simultaneous relay deaths and link cuts: `route_audit::failures::failures_at_one_instant::seeded` passes across sweeps (including `MOQ_ROUTE_SEED=13` and Weekly release's `MOQ_ROUTE_SEED=1584213028`) with zero duplicate group transfers on any link and zero reader stalls, gaps, or splices. Check the mirrored JS resume path (`js/net/src/resume.ts`) for the same case and fix both sides if it shares the bug.

Non-goals: relaxing the invariant to exempt in-flight groups during a switch; public API or wire changes (`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes).

## Plan

Release-blocking (`quest/0/` per `quest/README.md:78-82`): failed Weekly release's `route seeds` lane ([run 51778040394](https://github.com/moq-dev/moq/actions/runs/51778040394)) and reproduces across ~2.2% of seeds (~43% of 25-case sweeps), with a small repro at `MOQ_ROUTE_SEED=13`.

Decided 2026-12-25 (maintainer): ✅ keep the "no group crosses a link twice" invariant absolute: trace `MOQ_ROUTE_SEED=13` first, then fix the route switch or sender dedup on that session, and check mirrored JS resume code for the same case (rejected: exempting in-flight groups at switch).

### 1. Reproduce and trace the duplicate transfer

- Reproduce with `MOQ_ROUTE_SEED=13 MOQ_ROUTE_CASES=1` and Weekly release's seed `MOQ_ROUTE_SEED=1584213028 MOQ_ROUTE_CASES=1` on `route_audit::failures::failures_at_one_instant::seeded` (`rs/moq-net/tests/integration/route_audit/failures.rs:101-206`, assertion at `:180`; see also `rs/moq-net/tests/integration/route_audit/contest.rs:85`).
- Trace the exact sequence on the link carrying the duplicated group when two relays die and two links close simultaneously: identify whether the duplicate comes from a route switch re-requesting an in-flight or already-sent group over the same next-hop session, or from sender-side dedup/accounting on that session failing to suppress a resend.

### 2. Fix root cause and check JS parity

- Fix the route switch or per-session sender dedup in `rs/moq-net` so a group never crosses the same relay link twice during failover, without introducing stalls, missed groups, or unbounded per-session state.
- Inspect the mirrored JS resume/route-switch logic in `js/net/src/resume.ts` for the same simultaneous-failover case; if `js/net` can trigger the same duplicate delivery or resend, fix it in the same PR with a deterministic test.
- Note that `rs/moq-net/verify/failover/FailoverChain.tla` (`rs/moq-net/verify/failover/FailoverChain.cfg:18-24`) has no per-link duplicate invariant, so `verify-failover` alone does not prove this property; still run `verify-failover` (and `verify-resume` if `rs/moq-net/src/model/resume/` changes) to verify existing safety invariants stay green.

### 3. Verify

- Add a minimal deterministic regression test reproducing the exact switch/resend interleaving found in `MOQ_ROUTE_SEED=13`.
- Re-run `MOQ_ROUTE_SEED=13`, `MOQ_ROUTE_SEED=1584213028`, and a multi-case sweep (`MOQ_ROUTE_CASES=50`) of `failures_at_one_instant::seeded` with debug assertions and overflow checks enabled.
- Run `just check` and `just api-diff --deny --changed=origin/main` (plus `just test interop --all` if wire or session handling changes).

Public API: none. Wire: none.

## Closes

- [#14064](https://github.com/moq-dev/moq/issues/14064)

## Related

- [Keep what a lite-07 publisher told its subscriber across range moves](/quest/0.22.0/lite07-publisher-told-history.md) - sibling `rs/moq-net` publisher told-history dedup across range moves
- [Prove moq-net multi-hop failover and source-closure ordering with klaw and retire FailoverChain.tla](/quest/0.24/formal-invariants/moq-net-failover-chain.md) - formal failover verification (`FailoverChain.tla` lacks a per-link duplicate invariant)
