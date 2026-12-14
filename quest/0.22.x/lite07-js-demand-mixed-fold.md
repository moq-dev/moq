# [M] Bound mixed-policy demand edits in JS

## Goal

Retuning one of thousands of disjoint ranges in `@moq/net` should cost logarithmic work in the number held, including when subscribers use different priorities or orders. Keep the union and change notifications identical.

## Plan

[The Rust optimization](https://github.com/moq-dev/moq/pull/11656) found the same eager fold in `js/net/src/ranges.ts`: both edits materialize the previous union and `#moved` folds again and compares every range. Leave the fold lazy and check whether higher policies jointly hide the whole affected run. Compare change notifications against full folds, count work on two- and three-policy retunes and wide edits, and measure the JS update path.
