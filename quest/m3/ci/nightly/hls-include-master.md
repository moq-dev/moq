# [S] moq-hls's included master playlist regains its 12-05 speed

## Goal

`hls/include/master` in `rs/moq-hls/benches/include.rs` returns to its 12-05
speed, or the PR accepts the slowdown with a measured reason, so the next
`Nightly (Rust supplemental benchmarks)` reports no regression here.

## Plan

Found in Nightly [47670396955](https://github.com/moq-dev/moq/actions/runs/47670396955)
(`20ac31bc18`), paired against 12-05's `8cdf41b658` over 3 rounds. Every one
of the 9 cells (`1c`, `8c`, and `64c` by `1r`, `4r`, and `16r`) is +68.7% to
+82.4%. The `lookup` cells beside them did not move this time, so the cost is
in `Broadcaster::master_playlist`, not in routing a request. The uniform
slowdown across shapes points to a fixed per-render cost, not a per-include
one.

Suspect: [moq-dev/moq#10737](https://github.com/moq-dev/moq/pull/10737)
(`89fe5457d3`, follow a cold on-demand claim onto its job), which rewrote
`export/mod.rs`, `export/rendition.rs`, and `export/renditions.rs`. The other
moq-hls changes in the window are API cuts:
[moq-dev/moq#10682](https://github.com/moq-dev/moq/pull/10682) (`1e1b1a12c5`),
[moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) (`c945b3832f`),
and [moq-dev/moq#10687](https://github.com/moq-dev/moq/pull/10687) (`f0d31246f6`).
Confirm with instruction counts (`just rs instructions compare 8cdf41b658`;
see [the bench README](/bench/README.md)), bisect, then fix or accept with
numbers.

Public API: none expected. Wire: none.

## Related

- [moq-hls include lookups](/quest/m3/ci/nightly/hls-include-lookup.md) - the
  12-03 `lookup` regression in the same bench
