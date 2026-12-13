# [S] moq-net's deep-history fetch budget regains its 26%

## Goal

`track_fetch_budgets/history_16384/1` in `rs/moq-net/benches/track.rs`
returns to its 12-02 speed, or the PR accepts the slowdown with a measured
reason, so the next `Nightly (Rust bench targets)` reports no regression here.

## Plan

Found in Nightly [47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793)
(`a23ea8cc17`), paired against 12-02's `8d36b4c11a` over 3 rounds, so the
cause lies in one of the 77 commits between them. Of the net target's 1,744 cells, `track_fetch_budgets/history_16384/1` was the one
confirmed regression, at 26.1%. Only the `history_16384` cell regressed. That cell
completes 16,384 fetches of the same five groups that every cell builds, so
look for work that now scales with completed fetches, such as deadlines that
stay registered after a fetch completes.

Suspects that touch `model/track` in the window:
[moq-dev/moq#10307](https://github.com/moq-dev/moq/pull/10307) (`499672ad14`),
[moq-dev/moq#10388](https://github.com/moq-dev/moq/pull/10388) (`19d351098a`),
[moq-dev/moq#10364](https://github.com/moq-dev/moq/pull/10364) (`0b677c550c`),
[moq-dev/moq#10309](https://github.com/moq-dev/moq/pull/10309) (`b7f6580f9f`),
[moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178) (`ef1ce3874f`),
[moq-dev/moq#10177](https://github.com/moq-dev/moq/pull/10177) (`73f4f3e273`), and
[moq-dev/moq#10167](https://github.com/moq-dev/moq/pull/10167) (`d17721756b`).

`just rs instructions` does not count this target (`sh/rs/instructions.sh`
counts only single-threaded targets without I/O), so bisect with paired
wall-clock runs, which alternate both builds round by round to cancel host
drift: `just bench <commit> --benchmarks <file> -- -p moq-net --features _fuzz --bench track`, the file naming the `track_fetch_budgets` `history_16384` case as `swole list` prints it
([Paired comparison](/bench/README.md#paired-comparison)). A commit before [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) has Criterion benches, which swole cannot time, so pair those with that commit's own `just gh criterion` recipe. Then
either fix the slowdown, or accept it if the culprit traded the time for
correctness it needs, recording the culprit, the before/after numbers, and the
reason in the PR. Confirm the fix with a paired run against the culprit's
parent ([Paired comparison](/bench/README.md#paired-comparison), with
`BENCH_BASE` set to that commit). A fix in moq-net's track model keeps the JS counterpart
(`js/net/src/track.ts`) in step if it shares the cost.

Public API: none expected. Wire: none.
