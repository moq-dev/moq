# [L] Prove moq-net subscribe, dedup, and session invariants with kla and retire Subscribe TLA+ specs

## Goal

`moq-net`'s subscription accounting, relay N-to-1 deduplication, and session/announce/discovery lifecycles (`rs/moq-net/src/lite/{publisher,subscriber,session,announce,tracks}.rs`, `src/tail.rs`, `src/model/track/demand.rs`) are checked directly as pure `kla` state machines in `cargo nextest` (plus Verus where unbounded arithmetic or data-structure invariants warrant it), every unverified non-wire implicit invariant in these paths is extracted and proved or refuted with a counterexample fix/quest, and `rs/moq-net/verify/subscribe/` (`SubscribeAccounting.tla`, `SubscribeDedup.tla`) plus `.agents/skills/verify-subscribe/` are deleted.

Boundaries and non-goals: strict `lite-07` wire-affecting invariants run before freeze in lite07-wire-invariants (finished in [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)); Rust proofs only (no hand-written `js/net` formalization until [rs2ts-js](/quest/m5/rs2ts-js.md)); Verus proof of the full Rust subscription code stays speculative in [verus-subscribe](/quest/m5/verus-subscribe.md).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- ✅ Replace `SubscribeAccounting.tla` and `SubscribeDedup.tla` with pure `kio::model` state machines directly on the Rust implementation, retiring those `.tla` specs and deleting `subscribe-trace-validation.md` (rejected: keeping TLA+ specs with trace validation).
- ✅ Fix small non-breaking root causes inline; file reproducible fix quests for larger counterexamples.

Decided 2026-12-01 (maintainer, /quest-import of [#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ these checks run on `kla` once [moq's model checks run on kla](/quest/m3/formal-invariants/kla.md) lands, liveness (`SubscribeDedup.tla`'s `PROPERTIES` and relay dedup settlement) with `kla::live` (rejected: a liveness checker built into `kio::model`; TLC for liveness).

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works): ✅ moved to `m3` and gated on [simplify-net-model](/quest/m3/simplify-net-model.md) and [resume-track-consolidation](/quest/m3/resume-track-consolidation.md) so niche `moq-net/src/model` abstractions are cut before writing `kla` proofs for them (rejected: running in parallel with `simplify-net-model`).

Scope:
1. Port every safety and liveness rule from `SubscribeAccounting.tla` (including cut `GROUP_END` and plain-reset/WebTransport cases) and `SubscribeDedup.tla` (per-range `Priority`, `Group Order`, `Max Age` demand folding and relay deduplication) onto pure `kla` state machines driven by the real Rust code, asserting witness reachability so rules have teeth.
2. Extract and check unverified implicit invariants outside the wire pass:
   - Session, announce, and `Tracks` listing lifecycles (`PresentState`, synced mark liveness, `GoAway`/quiesce drain, local vs remote close parity, no abandoned streams holding credit).
   - `Demand` folding and subscriber tail cleanup under concurrent range updates, unsubscribes, and session aborts.
   - Cross-session isolation (a misbehaving peer or broken broadcast never panics, leaks unbounded state, or stalls unrelated broadcasts).
3. Extend the lite-07 accounting model (`rs/moq-net/src/lite/publisher/accounting_model.rs`, landed in [moq-dev/moq#10447](https://github.com/moq-dev/moq/pull/10447)) with a multi-frame group that finishes past the next start, so it reaches a reset that keeps the group header but cuts its `GROUP_END`, and asserts that `SUBSCRIBE_SKIP` names exactly the starts strictly inside the span (such as `1..3` for group `0` in the existing regression), not the group's own start, which the header already accounted for, and check that every byte of stream credit returns rather than only that no stream waits.
4. Delete `rs/moq-net/verify/subscribe/` and `.agents/skills/verify-subscribe/` once the `kla` tests match or exceed their coverage, update dependent quests that still cite `SubscribeAccounting.tla` (`quest/m4/group-takeover.md`, `quest/m5/verus-subscribe.md`) to reference the replacement Rust checks, and update `sh/coverage-tables.py` / Nightly `tla` matrix if needed.

Public API: none. Wire: none.

## Required

- [moq's model checks run on kla](/quest/m3/formal-invariants/kla.md) - checks `SubscribeDedup.tla`'s `PROPERTIES` and relay dedup settlement liveness without TLC
- [Audit and simplify niche features in moq-net's model](/quest/m3/simplify-net-model.md) - cuts niche model abstractions before proving them
- [Consolidate moq-net track and resume state machines](/quest/m3/resume-track-consolidation.md) - shapes `Record`/`Misses`/`Delivered` into pure per-key state machines before proving them

## Closes

- [#10541](https://github.com/moq-dev/moq/issues/10541)

## Related

- Prove lite-07 per-range subscription, drop, and reset accounting (settled in [moq-dev/moq#10447](https://github.com/moq-dev/moq/pull/10447)) - pre-freeze wire accounting checks, as `kio::model` searches in `rs/moq-net/src/lite/accounting_model.rs` and `rs/moq-net/src/lite/publisher/accounting_model.rs`
- [Verus proves moq-net's subscription accounting](/quest/m5/verus-subscribe.md) - optional unbounded Verus proof on the same Rust code
- [Shared group serving and ingest](/quest/m4/shared-serve.md) - touches the serving loop covered here
