# [M] Avoid quadratic work opening a recording after eviction

## Goal

Keep total work proportional to the number of missing single-group rows when a recording cursor finds the first available segment.

## Plan

In [the cursor yield test](https://github.com/moq-dev/moq/pull/11857), counting ready kio polls per task turn showed successive batches of four misses costing 95, 127, 159 and eventually 2,047 polls for both peek and next. Yielding bounds each turn but leaves the accumulated work quadratic.

Measure across window sizes with the same evicted groups. Trace the growing work through the ordered subscription each row opens and remove the repeated traversal where it originates. Preserve the initial skip boundary, gap and error handling, and the first available segment. Verify scaling and retain cooperative yields.
