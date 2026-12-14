# [S] Reduce JavaScript relay range-table test time

## Goal

Keep the full cold and warm range-table coverage in `just test js-peers` without nextest reporting `relay_fill_range_table` as slow on one core. Preserve case isolation and timeouts.

## Plan

Single-core runs during [moq-dev/moq#11734](https://github.com/moq-dev/moq/pull/11734) passed in 30.5 and 32.7 seconds, both marked SLOW. Measure the cost of starting a Bun relay for each `table_case` in `rs/moq-tokio/tests/integration/relay_fill.rs` and of waiting for each case to complete. Compare before and after with the same CPU affinity and case set.
