# [S] Revert #14351 (Carry side-table) and delete stale FailoverChain.tla

## Goal

Remove two pieces of dead weight from `rs/moq-net`:

1. Revert `#14351` (`1413b9801b`, +238 prod LOC `track/carry.rs` + `BroadcastData::carries` + `cache::Pool::carries` sweep list + `Slot::carried`) and simplify the `#14261` cache-oracle rule so a cold recreated relay track copy starts fresh rather than retaining an idle-track arrival ledger across dropped copies.
2. Delete the 235-commit-stale `FailoverChain.tla` spec and `verify-failover` skill (`rs/moq-net/verify/failover/`, `.agents/skills/verify-failover/`, `.claude/skills/verify-failover/`, and the now-empty `rest` matrix leg in `.github/workflows/suite-weekly.yml`), leaving `/quest/0.24/formal-invariants/moq-net-failover-chain.md` to build the executable `klaw` replacement.

Non-goals: writing the replacement `klaw` multi-hop failover proof now (stays in `/quest/0.24/formal-invariants/moq-net-failover-chain.md`), or deleting `WarmSettle.tla` / `verify-warm`.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14351` (`Carry`) and simplify its oracle rule, and delete/retire the 235-commit-stale `FailoverChain.tla` immediately (replacing it with `klaw` in `0.24`) (rejected: keeping `#14351`; keeping `FailoverChain.tla` and planning a re-sync quest).

Verified state on `main`:

- `rs/moq-net/src/model/track/carry.rs`, `broadcast.rs:132`, `cache.rs:286`, `slot.rs:38`: `#14351` added a parallel pool-billed LRU and sweep list solely to preserve arrival wall clocks after a relay already dropped an idle track copy; `js/net` never implemented it (its test in `js/net/src/cache-oracle.replay.test.ts:586` does not run a relay cache hop). Note `#14463` (`e6ae0977c5`), `#14483` (`c1e5ac3a14`), and `#14484` (`07cb3009c3`) subsequently touched `rs/moq-net/tests/integration/cache_oracle/` and `rs/moq-net/src/model/track/`.
- `.agents/skills/verify-failover/SKILL.md:42` and `.claude/skills/verify-failover/SKILL.md:42` are pinned to `a943b71567` (235 commits stale across covered files), causing repeated `REVIEW.md` drift and prose-exemption creep.

Steps:

1. **Revert `#14351` (`1413b9801b`) and simplify the cold-copy oracle rule**:
   - Delete `rs/moq-net/src/model/track/carry.rs` and remove `BroadcastData::carries`, `Pool::carries`, `CacheState::carry`, and `Slot::carried`, preserving `#14463`'s `Swept<u64>` fix and `#14483`/`#14484`'s oracle updates.
   - Update the `#14261` cache-oracle check/vector (`cross_copy_successor_age`) and `js/net/src/cache-oracle.replay.test.ts:586` so a relay that dropped an idle track copy treats the recreated copy's newly received groups as fresh rather than carrying arrival wall clocks across dropped copies (matching `js/net` and `AGENTS.md`).
2. **Delete stale `FailoverChain.tla` and `verify-failover` skill**:
   - Delete `rs/moq-net/verify/failover/` (`FailoverChain.tla` and all 7 `.cfg` files), `.agents/skills/verify-failover/`, and `.claude/skills/verify-failover/`.
   - Remove the empty `rest` leg from `.github/workflows/suite-weekly.yml` (keeping `warm` for `WarmSettle.tla`), and remove `verify-failover` references from `rs/moq-net/verify/README.md`, `rs/moq-net/tests/integration/failover_chain.rs`, and `sh/coverage-tables.py` (if listed explicitly).
   - Note: because this edits `.github/workflows/suite-weekly.yml`, the PR is High risk under `RISK.md` and requires maintainer approval to land.

Validation:

- Run `just rs fast moq-net`, `just js fast net`, `just gh test`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.

Public API: none. Wire: none.

## Related

- [Prove moq-net multi-hop failover and source-closure ordering with klaw](/quest/0.24/formal-invariants/moq-net-failover-chain.md) - builds the executable `klaw` proof replacing `FailoverChain.tla`
