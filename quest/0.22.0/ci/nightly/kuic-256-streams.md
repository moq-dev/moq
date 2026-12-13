# [S] kuic's 256-stream receive and churn regain their 12-03 speed

## Goal

The four kuic cells `Nightly (Rust shared bench targets)` confirmed slower on
12-04 return to their 12-03 speed, or the PR accepts the slowdown with a
measured reason, so the next run reports no regression here:

| Bench | Change | Base to head |
|---|---|---|
| `receive_lease/read/streams_256/packets_16` (`rs/kuic/benches/receive.rs`) | +20.9% | 1.64 ms to 1.98 ms |
| `receive_lease/read/streams_256/packets_2` | +22.7% | 298 µs to 367 µs |
| `receive_loss/streams_256/packets_2` | +23.5% | 390 µs to 485 µs |
| `group_churn/subs_256/churn_16` (`rs/kuic/benches/streams.rs`) | +11.5% | 331 µs to 369 µs |

## Plan

Found in Nightly [47365344448](https://github.com/moq-dev/moq/actions/runs/47365344448)
(`01c79c6a8a`), paired against 12-03's `a23ea8cc17` over 3 rounds. Only the
256-stream cells moved, so look for work that now scales with the number of
open streams per receive or per churn step.

kuic commits in the window, most likely first:
[moq-dev/moq#10378](https://github.com/moq-dev/moq/pull/10378) (`f182c72c64`,
receive streams through leases, which also rewrote the benches' `drain` helper),
[moq-dev/moq#10482](https://github.com/moq-dev/moq/pull/10482) (`bfbd67af67`,
`poll_*` as the only waits, touching `receive.rs` and `streams.rs`),
[moq-dev/moq#10464](https://github.com/moq-dev/moq/pull/10464) (`09758953f0`),
[moq-dev/moq#10452](https://github.com/moq-dev/moq/pull/10452) (`708a56dd79`),
[moq-dev/moq#10558](https://github.com/moq-dev/moq/pull/10558) (`87d8bf2253`),
[moq-dev/moq#10445](https://github.com/moq-dev/moq/pull/10445), and
[moq-dev/moq#10451](https://github.com/moq-dev/moq/pull/10451). Each side builds its
own bench harness, so a change to the harness alone (as in #10378) can move a
cell without the library slowing down. Separate the two before fixing anything.

Bisect with paired runs (the `receive` and `streams` benches require kuic's `_fuzz` feature)
([Paired comparison](/bench/README.md#paired-comparison)), for example
`BENCH_BASE=<commit> just gh criterion -p kuic --features kuic/fuzz --bench receive -- receive_lease/read/streams_256`. A commit before [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) has Criterion benches, which swole cannot time, so pair those with that commit's own `just gh criterion` recipe; after it, use `just bench <commit> -- -p kuic --features _fuzz --bench receive`.
Then either fix the slowdown, or accept it if the culprit traded the time for
something it needs, recording the culprit, the before/after numbers, and the
reason in the PR. Confirm the fix with a paired run against the culprit's parent.

Public API: none expected. Wire: none.
