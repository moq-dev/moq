# [L] Enforce proven lite-07 accounting, unified non-07 wait timer, and sound idle and live-join completion

## Goal

On `moq-lite-07` copies (Rust and `@moq/net`), arrival accounting never folds gaps under pool debt, `MAX_RUNS`, or drop eviction; `is_complete()` and `joins_answered()` stay open until every owed group and asked live-join/range answer has settled (including groups dropped when going idle or parked before `TRACK_INFO`); and non-`07` transports (`lite-05/06`, `moq-transport`) use one consistent timer derived from `max_delay` / `max_age` to stop waiting for old groups.

Non-goals: dropping `lite-05/06` timestamps or `FETCH` (handled in [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md) after `lite-07` becomes default); logical-track skip retention across route switches (handled in [moq-net-logical-track-skips](/quest/m2/moq-net-logical-track-skips.md)); shared tail-pool eviction across subscriptions (tracked in [proven-tail-shared-budget](/quest/m3/proven-tail-shared-budget.md)).

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes):

- ✅ Fix all three coupled `TrackState` tail/idle/join defects at their root in one `m2` quest gating [lite07-wire-invariants](/quest/m2/lite07-wire-invariants.md) and [lite07-finalize](/quest/m2/lite07-finalize.md), absorbing `quest/m3/proven-copy-arrivals-never-fold.md` (rejected: landing the piecemeal patch PRs or deferring to `m3`).
- ✅ Supersedes and closes [moq-dev/moq#9784](https://github.com/moq-dev/moq/pull/9784) (`fix/idle-copy-owes-tail`), [moq-dev/moq#9945](https://github.com/moq-dev/moq/pull/9945) (`fix/idle-cancel-parked-groups`), and [moq-dev/moq#9762](https://github.com/moq-dev/moq/pull/9762) (`fix/join-answered-as-copy-ends`), folding in #9945's idle-cancel ordering fix and #9762's recorded Decisions redesign instead of per-read gates.

Caused by:
- [moq-dev/moq#6183](https://github.com/moq-dev/moq/pull/6183) - `set_idle()` displaced open groups from `lookup` while leaving them counted as delivered in `arrivals`, and `begin_subscription` called `remove_subscribe` (aborting parked `TrackEntry` groups in `lookup`) before `set_idle()`.
- [moq-dev/moq#9316](https://github.com/moq-dev/moq/pull/9316) - `joins_answered()` flipped `false` on `Outcome::Ending` before `TailState::Pending` settled, and `is_complete()` ignored unanswered live joins.
- [moq-dev/moq#9883](https://github.com/moq-dev/moq/pull/9883) - made session `Tail::proven()` use `Ledger::proven()` but left `TrackState::arrivals` unproven, so pool debt (`shed_arrivals()`), `MAX_RUNS`, and `forget_drops()` still folded gaps on `lite-07` copies.

Scope and root fixes in Rust (`rs/moq-net/src/ledger.rs`, `rs/moq-net/src/model/track.rs`, `rs/moq-net/src/model/track/miss.rs`, `rs/moq-net/src/lite/subscriber.rs`) and JS (`js/net/src/track.ts`, `js/net/src/window.ts`):

1. **Proven `lite-07` arrivals vs unified non-`07` wait timer:**
   - Initialize `TrackState::arrivals` (and JS `#arrivals`) as `Ledger::proven()` when `state.proven` is set: never fold gaps via `shed_arrivals()`, `give_up_oldest()`, or `forget_drops()` (`track.rs:2516`, `3833`, `4266`). Under `MAX_RUNS`, forget the lowest run and let readers below `forgotten()` ask upstream through fill rather than claiming delivery.
   - For non-`07` copies (`lite-05/06` and `moq-transport`), use one consistent wait timer derived from `max_delay` / `max_age` (falling back to `ledger::GRACE` when unlimited) across both `miss_grace()` and `tail_deadline()`, removing the mismatch where `miss_grace()` clamps `Duration::MAX` while `tail_deadline()` does not.
2. **Hold tail and `joins_answered()` open until upstream answers settle (replacing #9762's per-read gate):**
   - Keep `TrackState::joins_answered()` (`track.rs:1766`) and JS `timeAnchors(producer).answersJoins` (`track.ts:1894`) `true` through `Outcome::Ending` while `TailState::Pending` is still open (flipping `false` only once the tail settles or the track aborts), so `Window` never falls back to local cache placement when `SUBSCRIBE_END` arrives ahead of `SUBSCRIBE_START`.
   - Hold the copy's tail state (`is_complete()` / `tail_deadline` / JS `#owes`) pending while any asked live join or range start is unanswered by upstream, governed by the same tail settlement rules as missing groups (unbounded on proven `lite-07`, timer-bounded on non-`07`). Do not add a per-read `awaits_answer` gate: `is_complete()`, fills, misses, `poll_complete`, and JS `hooks.spent` must all agree, and capped reads past their cap or at `final_key` still end immediately.
   - Mirror Rust's `Pending(None)` tail floor (`0..fin`) in JS `#tailFloor`.
3. **Sound idle teardown and cache-invariant settlement (replacing #9784 and folding #9945):**
   - In `rs/moq-net/src/lite/subscriber.rs` (`TrackServe::begin_subscription` idle cancel), call `producer.set_idle()` before `remove_subscribe(active.id)` so groups opened by `TrackEntry::accept` for still-parked streams are displaced cleanly instead of aborted in `lookup` with `Cancel`.
   - In `TrackState::set_idle()` (`track.rs:4861`), un-account every displaced unfinished group (so `arrivals` never counts an incomplete group dropped on idle as delivered), reopen a settled received end as pending when an owed group was dropped, and suspend gap/tail expiry while `Feed::Idle` across repeated idle transitions until the next feed answers (restarting grace from that answer for non-`07` copies). Address all #9784 review holes: `Ledger::forget` gap aging when dropping the last key of a run, `FeedStart::Unknown` / `Pending(None)` owed-floor consistency via one shared helper, and surviving multiple idle transitions without losing owed groups.
   - Fix `tail_floor()` (`track.rs:4775`) and `find_landable()` (`track.rs:4452`) so `FeedStart::Unknown` does not silently raise the floor to `arrivals.first()` based on whichever group happened to warm the cache first, and fix `is_settled()` (`track.rs:4799`) so evicting an unfinished group from `lookup` cannot flip `is_settled()` to `true` and latch a clean end.

Validation:
- Regression tests in Rust and JS covering: proven `arrivals` under pool pressure / `MAX_RUNS` / drop eviction; `SUBSCRIBE_END` before `SUBSCRIBE_START` (arrival and ordered reads, capped reads, `is_complete()` consistency, no local fallback placement); idle cancellation with open groups, parked streams before `TRACK_INFO`, double-idle transitions, and abort-while-idle; and non-`07` timer expiry from `max_delay`/`max_age`.
- Run `/verify-subscribe`, `/verify-resume`, `just check`, and `just test interop --all`.

Public API: none. Wire: none.

## Related

- [Proven subscription tails share one memory budget](/quest/m3/proven-tail-shared-budget.md) - shared pool eviction across proven tails
- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - sibling `TrackState` root-cause fix
- [Retain identity-scoped skips on the logical track across route switches](/quest/m2/moq-net-logical-track-skips.md) - sibling route-switch root-cause fix
