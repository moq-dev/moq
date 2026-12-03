# [S] moq-mux's flat decode clock drain regains its 11%

## Goal

`decode_clock_drain/flat/4096B/10000` in `rs/moq-mux/benches/decode_clock.rs`
returns to its 12-02 speed, or the PR accepts the slowdown with a measured
reason, so the next `Nightly (Rust supplemental benchmarks)` reports no
regression here.

## Plan

Found in Nightly [47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793)
(`a23ea8cc17`), paired against 12-02's `8d36b4c11a` over 3 rounds, so the
cause lies in one of the 77 commits between them. `decode_clock_drain/flat/4096B/10000` regressed by 11.4%.

Suspects that touch moq-mux in the window:
[moq-dev/moq#10436](https://github.com/moq-dev/moq/pull/10436) (`9987317d52`,
Rust playback stats), [moq-dev/moq#10433](https://github.com/moq-dev/moq/pull/10433)
(`6105a2544d`, TS PCR and clock steps), [moq-dev/moq#10432](https://github.com/moq-dev/moq/pull/10432)
(`ad55afde10`), [moq-dev/moq#10304](https://github.com/moq-dev/moq/pull/10304)
(`89187fb0c6`, raw MPEG-TS passthrough), and [moq-dev/moq#10179](https://github.com/moq-dev/moq/pull/10179)
(`ec4c9c2d93`, kodecs-h265).

Bisect with instruction counts (`nix develop --command just rs instructions
compare <base> --benchmarks <file>`; see [the bench README](/bench/README.md)) rather than wall
clock, since shared hosts make wall-clock bisects blame the wrong commit. Then
either fix the slowdown, or accept it if the culprit traded the time for
correctness it needs, recording the culprit, the before/after numbers, and the
reason in the PR. Confirm the fix with a paired run against the culprit's
parent ([Paired comparison](/bench/README.md#paired-comparison), with
`BENCH_BASE` set to that commit).

Public API: none expected. Wire: none.
