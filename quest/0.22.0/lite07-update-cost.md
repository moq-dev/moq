# [S] Verify the remaining lite-07 publisher cost per SUBSCRIBE_UPDATE

## Goal

Measure the end-to-end cost of a one-range edit or retune after the demand, ranked read and waiting-range fixes. A subscription with thousands of settled ranges should pay for the change and the groups in flight without walking all live ranges on every update.

## Plan

- Re-run the Rust `publisher_update` sweep with `swole sim` against [the publisher steering fix](https://github.com/moq-dev/moq/pull/11523). Compare disjoint and overlapping ranges across both group counts, including the relay edit.
- Attribute any remaining slope with `swole inspect`, including the previously unattributed walk over cover runs. Fix remaining publisher walks and report instructions per update at the largest subscription.

## Required

- [Bound the demand fold per range change across several policies](/quest/0.22.0/lite07-demand-mixed-fold.md) - avoid refolding the union on each retune
- [Bound the ranked pick per read across a lite-07 subscription's ranges](/quest/0.22.0/lite07-ranked-pick-cost.md) - avoid rescanning the cursor on each read
- [Stop a lite-07 run loop walking every waiting range per poll](/quest/0.22.0/lite07-waiting-ranges-poll.md) - bound the work of reporting starts
