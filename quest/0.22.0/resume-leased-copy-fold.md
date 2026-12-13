# [M] Compact delivery records past expired groups on leased copies

## Goal

A reader holding a group across a route switch can keep reading sparse groups
without its delivery record growing by one run per group after the publisher's
max age rules out the old copy's unread boundary group. Preserve reoffers when
a wider budget can still recover that group in Rust and JS.

## Plan

Found in [moq-dev/moq#11590](https://github.com/moq-dev/moq/pull/11590).
Reproduce with a one-second reader budget and a two-second publisher max age.
Keep a lease on A, leave group 1 without a declared end or successor there,
switch to B, read 2 and 3, then let an idle read skip 1. Continue with sparse
keys on B. Rust's `forget_past` and `forget_past_locked` and JS's `forgetPast`
can keep 1 indefinitely because the old copy alone cannot age it out. Check
the serving copy's verdict at the publisher's max age when deciding which
groups still prevent compaction. Exercise nested readers and widening before
expiry with simulated time.

## Related

- [Reoffer skipped groups after widening](/quest/0.22.0/resume-owed-gap-fixes.md)
