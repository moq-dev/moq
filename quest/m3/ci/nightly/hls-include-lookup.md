# [S] moq-hls include lookups regain their 20%

## Goal

`hls/include/lookup` in `rs/moq-hls/benches/include.rs` returns to its 12-02
speed, or the PR accepts the slowdown with a measured reason, so the next
`Nightly (Rust supplemental benchmarks)` reports no regression here.

## Plan

Found in Nightly [47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793)
(`a23ea8cc17`), paired against 12-02's `8d36b4c11a` over 3 rounds, so the
cause lies in one of the 77 commits between them. Every one of the 9 cells (`1c`, `8c`, and `64c` by `1r`, `4r`, and `16r`)
regressed by 20.1% to 21.6%. A uniform cost like that suggests per-lookup work
that is new.

Suspect: [moq-dev/moq#10343](https://github.com/moq-dev/moq/pull/10343)
(`55ec711187`, the Server evicts idle broadcasts, takes per-request options,
coalesces segment fetches, and waits for a cold index). Idle eviction may
touch shared state on every lookup. The other moq-hls change in the window is
`1e43d7362d` ([moq-dev/moq#10183](https://github.com/moq-dev/moq/pull/10183),
which restored `Sync`).

`just rs instructions` does not count this target (`sh/rs/instructions.sh`
counts only single-threaded targets without I/O), so bisect with paired
wall-clock runs, which alternate both builds round by round to cancel host
drift: `just bench <commit> --benchmarks <file> -- -p moq-hls --bench include`, the file naming the `hls_include::lookup` cases as `swole list` prints them
([Paired comparison](/bench/README.md#paired-comparison)). A commit before [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) has Criterion benches, which swole cannot time, so pair those with that commit's own `just gh criterion` recipe. Then
either fix the slowdown, or accept it if the culprit traded the time for
correctness it needs, recording the culprit, the before/after numbers, and the
reason in the PR. Confirm the fix with a paired run against the culprit's
parent ([Paired comparison](/bench/README.md#paired-comparison), with
`BENCH_BASE` set to that commit).

Public API: none expected. Wire: none.
