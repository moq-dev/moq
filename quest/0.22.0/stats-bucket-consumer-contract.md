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

- Model the Rust listing as one enum (such as `Live(Tracks)`, `Ended`, `Failed(err)`) and queue pending runs in order, clearing one only on `Removed`.
- Change only behavior, not `BucketConsumer`'s signatures, so this stays patch-safe.
- Test that a slow reader sees each run's last frame, and that a listing error ends the reader under the chosen contract.

## Waiting

- Maintainer: Which contract should both bucket readers share when a listing fails or a newer run appears while one is still being read?
  - Drain then fail (Recommended) - Read the current and queued runs to their ends, then return the listing error as the terminal result. js/stats' `BucketReader` adopts the same rule in the same PR. No run's final counters are lost.
  - Supersede and close - Rust matches js/stats as shipped: a newer run replaces the current one, and a listing failure ends the reader at once. This is simpler, but a run's last counters can be skipped.

## Related

- [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003) - added `BucketConsumer`, where `quest review`'s tiebreaker recommended this
