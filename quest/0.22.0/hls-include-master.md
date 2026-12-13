# [S] moq-hls's included master playlist regains its 12-05 speed

## Goal

`hls_include::master` (Criterion-era `hls/include/master`) in
`rs/moq-hls/benches/include.rs` returns to its 12-05
speed, or the PR accepts the slowdown with a measured reason, so the next
`Nightly (Rust supplemental benchmarks)` reports no regression here.

## Plan

Found in Nightly [47670396955](https://github.com/moq-dev/moq/actions/runs/47670396955)
(`20ac31bc18`), paired against 12-05's `8cdf41b658` over 3 rounds. Every one
of the 9 cells (`1c`, `8c`, and `64c` by `1r`, `4r`, and `16r`) is +68.7% to
+82.4%. The `lookup` cells beside them did not move this time, so the cost is
in `Broadcaster::master_playlist`, not in routing a request. Compare the
absolute increase across the nine shapes (1 to 1,024 variants) to tell a
fixed per-render cost from per-include or per-rendition work.

Suspect: [moq-dev/moq#10737](https://github.com/moq-dev/moq/pull/10737)
(`89fe5457d3`, follow a cold on-demand claim onto its job), which rewrote
`export/mod.rs`, `export/rendition.rs`, and `export/renditions.rs`. The other
moq-hls changes in the window are API cuts:
[moq-dev/moq#10682](https://github.com/moq-dev/moq/pull/10682) (`1e1b1a12c5`),
[moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) (`c945b3832f`),
and [moq-dev/moq#10687](https://github.com/moq-dev/moq/pull/10687) (`f0d31246f6`).
`sh/rs/instructions.sh` does not count this target. The whole window predates
[moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854)'s move from
Criterion to swole, so bisect it with paired Criterion runs from a checkout
inside the window, using that checkout's own recipe
(`BENCH_BASE=8cdf41b658 just gh criterion -p moq-hls --bench include -- hls/include/master`).
Measure the fix on `main` with swole against a swole-era base
(`just bench <base> --benchmarks <file> -- -p moq-hls --bench include`, the
file naming the `hls_include::master` cases as `swole list` prints them; see
[Paired comparison](/bench/README.md#paired-comparison)), since swole times
a Criterion-era base as none. Then fix or accept with numbers.

Public API: none expected. Wire: none.

## Related

- [moq-hls include lookups](/quest/0.22.0/ci/nightly/hls-include-lookup.md) - the
  12-03 `lookup` regression in the same bench
