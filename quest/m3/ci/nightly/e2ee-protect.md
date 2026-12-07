# [S] moq-e2ee protection regains its 12-02 speed

## Goal

`protect/datagram_opus160` and `protect/grouped_1k` in
`rs/moq-e2ee/benches/protect.rs` return to their 12-02 speed, or the PR accepts
the slowdown with a measured reason, so the next
`Nightly (Rust supplemental benchmarks)` reports no regression here.

## Plan

Found in Nightly [47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793)
(`a23ea8cc17`), paired against 12-02's `8d36b4c11a` over 3 rounds, so the
cause lies in one of the 77 commits between them. `protect/datagram_opus160`
regressed by 58.7% and `protect/grouped_1k` by 16.5%. The bench itself changed
in the window: `datagram_opus160` now advances 20 ms per datagram instead of
1 ms, and both cells clone `Bytes` inside the timed loop instead of borrowing.
Before bisecting, run both bench versions on equivalent workloads to separate
the measurement change from protection cost. If the measurement change explains
the delta, accept it and delete this quest.

Suspects: [moq-dev/moq#10184](https://github.com/moq-dev/moq/pull/10184)
(`9ff8b85ab9`, the finished `moq-e2ee-01` format) and
[moq-dev/moq#10411](https://github.com/moq-dev/moq/pull/10411) (`7196fac832`,
which grouped the credential key ID and secret). A format change that adds work
per object may be intended. If so, accept it with measurements.

Bisect with instruction counts (`nix develop --command just rs instructions
compare <base> --benchmarks <file>`; see [the bench README](/bench/README.md))
rather than wall clock, since shared hosts make wall-clock bisects blame the
wrong commit. Then either fix the slowdown, or accept it if the culprit traded
the time for correctness it needs, recording the culprit, the before/after
numbers, and the reason in the PR. Confirm the fix with a paired run against
the culprit's parent ([Paired comparison](/bench/README.md#paired-comparison),
with `BENCH_BASE` set to that commit).

Public API: none expected. Wire: none. A fix that changes the `moq-e2ee-01`
format is a wire change: ask first.
