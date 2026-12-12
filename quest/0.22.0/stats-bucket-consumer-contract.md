# [S] One bucket-reader contract for moq-stats and js/stats

## Goal

`moq_stats::consume::BucketConsumer` and js/stats' `BucketReader` follow a bucket across its counter runs under one shared contract. A reader that polls slower than a run lasts still sees each run's final counters, and a listing failure ends the reader the same way in both languages.

Today the Rust reader, added in [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003), has these problems:
- It keeps three sibling `Option`s (`tracks`, `run`, `next`).
- It reports a listing error once, then later returns `Ok(None)` as if the broadcast ended, so `while let Some(f) = bucket.next().await?` misses the tail.
- It drops a queued run when that run's `Finished` arrives, though a finished track stays readable while cached.
- A second `Added` overwrites the single `next` slot.

js/stats' `BucketReader` (`js/stats/src/consumer.ts`) instead closes at once on a listing failure and lets a newer run supersede the current one.

## Plan

✅ [Maintainer decision](https://github.com/moq-dev/moq/pull/11003#issuecomment-7637509542): implement **drain then fail** in this follow-up. Both Rust and js/stats must read the current run and every queued run to the end, in order, then return the listing error as the terminal result. Change both readers in the same PR so slow readers keep each run's final counters.

Rejected replacing the current run with each newer run and failing immediately on a listing error in [the audit PR](https://github.com/moq-dev/moq/pull/11003). That can skip final counters.

- Model the Rust listing as one enum (such as `Live(Tracks)`, `Ended`, `Failed(err)`) and queue pending runs in order, clearing one only on `Removed`.
- Change only behavior, not `BucketConsumer`'s signatures, so this stays patch-safe.
- Test in both languages that a slow reader sees each run's last frame before it receives the terminal listing error.

## Related

- [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003) - added `BucketConsumer`, where `quest review`'s tiebreaker recommended this
