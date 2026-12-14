# [S] Speed up the relay stats cache rejoin test

## Goal

Keep `stats_cache::stats_keep_cache_capacity_under_rejoins` out of nextest's slow report while preserving the regression check for cache growth with stats enabled and repeated session replacement on both lite-06 and lite-03.

## Plan

Local [PR 11578](https://github.com/moq-dev/moq/pull/11578) CI reported SLOW at 60 seconds and finished this test in 99.991 seconds. Measure where the simulation spends time in `rs/moq-relay/tests/integration/stats_cache.rs`. Reduce simulated work while still driving the pool past warmup and checking its peak against capacity plus two groups. Verify the original retention bug still fails the test.
