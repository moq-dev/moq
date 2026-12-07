# [M] Re-ask upstream for cached groups in bounded SUBSCRIBE ranges past finite max age

## Goal

Ensure a relay never answers a bounded `SUBSCRIBE` range from cache under a finite `max_age` unless it can prove upstream would still serve the group (via `GROUP_END`, a known successor, or a live feed that would bring one), asking upstream again otherwise. `fetch_group` already does this (`TrackState::unproven_fresh` in `rs/moq-net/src/model/track.rs`, landed by [moq-dev/moq#11044](https://github.com/moq-dev/moq/pull/11044)).

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [#10628](https://github.com/moq-dev/moq/issues/10628)): ✅ under a finite `max_age`, ask upstream again for a cached group that has neither a `GROUP_END` nor a known successor, upholding the `AGENTS.md` cache-transparency invariant (rejected: bounding the cache hit by local wall clock since arrival).

What [#11044](https://github.com/moq-dev/moq/pull/11044) learned about the bounded case:

- A warm lite-07 copy serving a second bounded reader of group 0 is fed by a fresh bounded upstream subscription (`Fed::Groups(0..1)`). Upstream answers that range with `Old`, but the cursor hands out the held group before the answer arrives.
- Routing the held group through the cursor's head fill (`Cursor::ask_head`) with `fill::FillGroups::wanted` skipping its cache answer hangs: the fill rides the copy's one subscription, and a range already asked gets no new answer.
- Stamping a reader's start against `TrackState::cached` fails: a front's resume layer creates the copy's cursor after the group lands.
- Regression tests: the `max_age_reask` integration tests hold a warm and a cold relay side by side; extend them with a bounded `SUBSCRIBE` case (group 0 alone, publisher moves past `max_age`, warm read equals cold read) and a concurrent case (a second bounded reader while the first's range is still asked).

## Waiting

- Maintainer: How should a bounded SUBSCRIBE on a relay copy re-ask upstream for a held group it cannot prove fresh, when the copy's own bounded subscription already feeds that group?
  - Wait on the range's answer (Recommended) - the cursor holds an unproven group until upstream answers its range (the group again, or `SUBSCRIBE_OLD`), and the copy records an `Old` verdict for a held group too (today `drop_unfed` skips held groups); no extra streams, but it changes lite-07 range-answer accounting
  - One-shot recovery - re-ask each held unproven group on its own one-shot SUBSCRIBE (like `RangeFills`' `Recovery`), independent of the feeding subscription; simpler to reason about, costs one extra request per re-ask
  - Accept the gap - only `fetch_group` re-asks; document that a bounded SUBSCRIBE may serve a held group upstream would call old

## Closes

- [#10628](https://github.com/moq-dev/moq/issues/10628)
