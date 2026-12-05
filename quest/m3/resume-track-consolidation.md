# [L] Consolidate moq-net track and resume state machines

## Goal

`moq-net`'s `Record`, `Misses`, and `Delivered` bookkeeping is unified into one clear per-key lifecycle state machine across Rust (`rs/moq-net/src/model/`) and JS (`js/net/src/`), and `resume::Reader` stops duplicating `track::Subscriber` invariants externally across N cursors with split-lock `Idle`/`disarm` workarounds, shaping the Rust state machines cleanly for `kio::model` checking so future changes stop spinning into multi-PR patch chains.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ plan the architectural consolidation in `m3` after `0.22.0` ships (rejected: continuing one-off patches without addressing root complexity).

Updated 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants): ✅ drop TLA+ expansion here and fold deleted `quest/m3/verify-failover-source-closure.md` into [moq-net-resume-failover](/quest/m3/formal-invariants/moq-net-resume-failover.md) in `m3` (moved from `m4` on 2026-12-04), which replaces `ResumeReader.tla`, `FailoverChain.tla`, and `StaleRecover.tla` with pure `kio::model` checks directly on the consolidated Rust state machines (rejected: extending `.tla` specs in `m3`).

Why: the 2026-11-28 audit found an 8-PR, ~80-round patch chain across `track.rs` (40,843 lines), `resume.rs` (17,506 lines), `track.ts` (7,546 lines), and `resume.ts` (3,941 lines) ([moq-dev/moq#9529](https://github.com/moq-dev/moq/pull/9529), [#9564](https://github.com/moq-dev/moq/pull/9564), [#9577](https://github.com/moq-dev/moq/pull/9577), [#9619](https://github.com/moq-dev/moq/pull/9619), [#9718](https://github.com/moq-dev/moq/pull/9718), [#9748](https://github.com/moq-dev/moq/pull/9748), [#9750](https://github.com/moq-dev/moq/pull/9750), [#9846](https://github.com/moq-dev/moq/pull/9846)). Root causes:
1. `resume::Reader` externally multiplexes N `track::Subscriber` cursors, duplicating `forget_past`/`lowest_owed`, `Copy::drains`/`rescan_drains`, `fill_owes_below`/`cached_in`/`disarm`, and nested `unjudged` tracking in both Rust and JS.
2. Fragmented bookkeeping: `Record` holds 6 parallel structures, `Misses` holds 7, `demand.rs` maintains parallel refusal-epoch bookkeeping (`#9495`), and `Idle` gates span separate lock acquisitions.
3. The old TLA+ models excluded ordered reads, budgets/expiry, range edits, drops, refusals, and caps, leaving the highest-churn paths unverified.

Guidance:
- Builds on [moq-dev/moq#9719](https://github.com/moq-dev/moq/pull/9719) (which deleted `stale_budget`, `Start::Unresolved`, and `withheld`) and coordinates with [recover-group-provenance](/quest/m3/recover-group-provenance.md).
- Follow `REVIEW.md` -> State ("One enum per lifecycle", "One lock per value"): collapse overlapping key-state sets in `Record`/`Misses`/`Delivered` into one explicit per-key state machine, remove split-lock `Idle`/`disarm` retry hacks, and evaluate keeping the Rust lite-07 subscription open on finished tracks (like JS) to delete `demand.rs`'s parallel `FinishedServe`/`refusals` layer.
- Keep the consolidated per-key and resume transition logic pure (`Clone + Eq + Hash` state separated from wakers/I/O) so [moq-net-resume-failover](/quest/m3/formal-invariants/moq-net-resume-failover.md) can check ordered reads, range edits, budgets, and drops directly with `kio::model`.

Public API: none. Wire: none.

## Related

- [Fix moq-net resume reader audit bugs](/quest/m3/resume-reader-audit-fixes.md) - immediate point fixes for the verified audit bugs
- [Recover group provenance across route switches](/quest/m3/recover-group-provenance.md) - per-group delivery provenance on relay copies
- [Prove moq-net resume, failover, and recovery invariants with kio::model and retire their TLA+ specs](/quest/m3/formal-invariants/moq-net-resume-failover.md) - replaces the TLA+ specs with `kio::model` checks over the consolidated state machine
