# [S] Add headless JS benchmarks for @moq/room, @moq/auth, and @moq/stats

## Goal

`@moq/room`, `@moq/auth`, and `@moq/stats` each have headless Bun/Node CSV
benchmarks (no browser) covering their core fan-out and parsing paths, wired
into Nightly's `js` leg (`sh/gh/nightly.sh`) so their series appear in the
nightly benchmark report.

Non-goals: browser/Playwright/Chromium benchmarks, optimizing the packages, or
changing public TypeScript APIs.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ non-browser headless JS
CSV benches in `0.22.x`, wired into Nightly (`sh/gh/nightly.sh` `js` leg).

`js/room` (16 source files), `js/auth` (18 source files), and `js/stats` (7
source files) currently have zero benchmarks.

Follow the existing `js/*/bench/*.ts` CSV contract documented in
`bench/README.md` (measured columns use unit suffixes like `ns_per_op`,
`us_per_msg`, `mib_per_s`; workload axes stay in dimension columns; verify
exact output correctness outside timing):

- **`js/room/bench/room.ts`:** sweep participants (4, 16, 64) x event rate
  (presence metadata updates, chat messages, and remote broadcast join/leave
  churn) over in-memory broadcasts/signals, verifying every participant
  converges to the exact final roster and message count.
- **`js/auth/bench/jwt.ts`:** sweep signing/verification algorithms (HS256,
  ES256, EdDSA) x key-set sizes (1, 16, 256) and claim/prefix grant sizes for
  sign, verify, and path-claim matching, verifying valid accepts and forged/
  expired refusals.
- **`js/stats/bench/stats.ts`:** sweep tracked broadcasts/routes (64, 512,
  4096) x frame update bursts through `js/stats` frame decode and consumer
  merge, verifying aggregated totals.
- Add `just js` recipes (`room-bench`, `auth-bench`, `stats-bench`) in
  `js/justfile` and register them in `sh/gh/nightly.sh`'s `js` leg. Confirm
  `just gh nightly js` validates and produces clean `report.json` series.

Public API: none. Wire: none.
