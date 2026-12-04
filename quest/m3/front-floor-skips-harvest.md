# [M] Harvest below-floor skips once per generation on fronts and port to JS

## Goal

Relay fronts harvest below-floor skips once per generation (instead of O(readers x runs) per route switch), clear `copy.fills` when promoting a retained fill copy on failover, and mirror live-copy floor-skip harvesting in `@moq/net` fronts.

Non-goals: changing `moq-lite` wire formats or re-litigating `Skips` eviction under pool pressure (already folded into `quest/m2/lite07-wire-invariants/cache-gap-soundness.md`).

## Plan

Combines [moq-dev/moq#10276](https://github.com/moq-dev/moq/issues/10276) items 1 and 2 with [moq-dev/moq#10296](https://github.com/moq-dev/moq/issues/10296) item 2 (all in `keep_floor_skips`, caused by [moq-dev/moq#10095](https://github.com/moq-dev/moq/pull/10095)). Item 3 of `#10276` is already tracked in `quest/m2/lite07-wire-invariants/cache-gap-soundness.md`, and item 1 of `#10296` is tracked in [lite06-name-history-fixes](/quest/m3/lite06-name-history-fixes.md) (required below so `#10296` closes only once both halves land).

Steps:
- Move below-floor skip harvesting (`keep_floor_skips`, `rs/moq-net/src/model/resume.rs`) so the initial scan on a route switch is deduplicated once per generation on the front (instead of O(readers x runs) `drops_changes.since(0)` scans under the copy lock) AND keep consuming subsequent skip revisions that arrive below an active reader's resume floor without another route switch. Add a failover fan-out benchmark swept across readers and skip runs (`AGENTS.md`).
- Clear `copy.fills` when `Reader::sync` promotes a retained fill copy on B -> C -> B failover so the promoted serving copy does not delay `SKIP`s.
- Port the front-level live-copy floor-skip harvest (initial deduplicated scan plus ongoing revision consumption) to `js/net/src/resume.ts` (`trySkip` currently reads only `this.route.skips` populated on copy drop).
- Add regression tests in Rust and JS for promoted-fill failover `SKIP` delivery, live-copy JS floor skips, and a late `SKIP` arriving below the resume floor after the initial scan with no further route switch.

Public API: none. Wire: none.

## Required

- [Fix lite-05/06 name_history marking queued and narrowed-budget history Final (Rust and JS)](/quest/m3/lite06-name-history-fixes.md) - lands `#10296` item 1 before this quest closes `#10296`
- [Prove cache and proven-gap soundness](/quest/m2/lite07-wire-invariants/cache-gap-soundness.md) - lands `#10276` item 3 (`Skips` eviction under pool pressure) before this quest closes `#10276`

## Closes

- [#10276](https://github.com/moq-dev/moq/issues/10276)
- [#10296](https://github.com/moq-dev/moq/issues/10296)
