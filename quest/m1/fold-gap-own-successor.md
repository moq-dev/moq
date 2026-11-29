# [M] A reader's budget fold judges each gap by its own successor

## Goal

A reader's budget fold (`forget_past_budget` in `rs/moq-net`, `#forgetPastBudget` in `js/net`) writes off a gap in its hand-out record only once every key in that gap is past its budget as that key's own verdict judges it. A gap whose own successor arrived more recently than the handed-out group above it, or carries no timestamp, stays owed. That way a reader that folded asks for the same keys a fresh reader with the same range and budget asks for.

## Plan

Found while fixing `js-arrival-budget-steps`: both sides fold every gap below the oldest handed-out group above a gap once *that group* is stale, on the premise that group timestamps never rewind. The wall clock breaks that premise, since arrival order is not key order. So does an unstamped successor, which `reach` treats as unbounded.

Repro shape (JS, the same setup as `track.test.ts` "an arrival read asks for the keys below a late empty group under a group its fill floor passed"):

- An arrival read under a 50 ms budget hands out 40 and 60, with a skipped, cached 12 holding the floor.
- An empty 30 lands and is handed out once a widening offers 12 again.
- The fold then judges 30 by 40's old arrival and writes off 13..29, though 29's successor (30) arrived just now. A fresh reader asks for 29.

Fix: before a fold writes off a gap, judge it by the key just below its top, the newest key in the gap, which shares the gap's successor. Fold only when that key is stale too (wall clock from the gap's own successor's arrival, media time from its own reach). Keep the fold one split per run, not one per key. Mirror the change in Rust and JS in the same PR, and run `/verify-resume` (fold and copy retention).

Tests: a differential test on each side, comparing the fold's verdict with a per-key `is_stale` / `#staleAt` over random landings, including late and unstamped ones.

Public API: none. Wire: none.

## Related

- [One steady broadcast stops growing the relay and the TS passthrough](/quest/m1/steady-broadcast-growth.md) - reworks the same records' folding under pool pressure
