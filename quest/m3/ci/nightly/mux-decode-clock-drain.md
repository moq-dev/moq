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

The bench compiles only `src/container/decode.rs` (through `#[path]`) plus
`kio::clock::Instant` and `bytes`, and none of these changed between the two
commits. One cell out of 18 moving on unchanged source matches the
layout and runner drift described in [Paired comparison](/bench/README.md#paired-comparison).
First rerun the original pair: `BENCH_BASE=8d36b4c11a` with
`just gh criterion -p moq-mux --bench decode_clock -- decode_clock_drain/flat`
on a checkout of `a23ea8cc17` (both commits predate [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854), which replaced that recipe with `just bench`). Also compare `decode_clock`'s instruction counts
across the same pair (`nix develop --command just rs instructions compare
8d36b4c11a` from `a23ea8cc17`; the target is counted). The command's exit
status is not the verdict: read `decode_clock_drain/flat/4096B/10000`'s entry in
the run's `paired.json`. If that entry measured no regression and the counts are
flat, record the result as drift in the
[nightly epic](/quest/m3/ci/nightly/README.md) and delete this quest. If the entry is missing or unconfirmed, rerun it.
If it is a regression, find which dependency or build change moved the
generated code.

Public API: none expected. Wire: none.
