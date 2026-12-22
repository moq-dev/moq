# [M] Spike: one logical track per front instead of failover in every reader

## Goal

A measured verdict on whether each front can keep one logical `TrackState` that the serving route feeds, so readers become plain `track::Subscriber`s and per-reader failover goes away. The spike is a draft PR that never merges. Its verdict updates the proof quests that wait on it.

Non-goals: merging the prototype; JS (it follows a positive verdict); wire or public API changes.

## Plan

Decided 2026-12-21 (maintainer, repository audit): ✅ spike this before proving the current failover engine (rejected: proving the current design and leaving this as an issue; running both at once).

Why: every reader does its own failover today, through a list of route copies and its own record of what is lacking, owed, kept out and backfilled (`rs/moq-net/src/model/resume/`). That is 6,528 lines of non-test Rust, and 79 of its 180 commits since 2026-11-01 are fixes.

An earlier plan, [moq-dev/moq#10821](https://github.com/moq-dev/moq/issues/10821), was dropped for having no target design and being too large for one PR. This tests one concrete design first.

Design to test:

- The serving copy inserts its group handles into the front's `TrackState`. A route change swaps the feeder. Gaps below the switch go to the existing fill engine.
- `reader.rs`, `copy.rs`, `fold.rs` and `subscriber.rs` go; `recover.rs` stays.
- Sharing group handles must add no frame copy and no task hop per read, the reason [moq-dev/moq#4741](https://github.com/moq-dev/moq/pull/4741) rejected a pump.

Answer with evidence:

1. Does it pass `resume_model.rs`, which already defines correct as what one plain cursor on the logical track would see? List each case that fails and whether the design or the prototype is at fault.
2. What do `just bench-fanout` and per-reader memory show against `origin/main`?
3. Can it land in separate steps, and which?

On yes, replace the waiting proof quests with ones for the new design and add quests for the landing steps, in Rust and JS. On no, record why in both proof quests and remove their `## Required` entry.

Public API: none. Wire: none.

## Role

- advice - the deliverable is a design verdict

## Closes

- [#12930](https://github.com/moq-dev/moq/issues/12930)

## Related

- [Warm copy selection](/quest/0.23/cache-routing/select.md) - also wants one shared copy per track
