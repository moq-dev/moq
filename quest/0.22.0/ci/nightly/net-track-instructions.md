# [S] Count moq-net's track benches' instructions every night

## Goal

`sh/rs/instructions.sh` counts `moq-net track`'s benches, so a cost change in
the track model shows as a repeatable instruction count instead of a wall-clock
alarm on a sub-microsecond call.

## Plan

Found in [moq-dev/moq#11496](https://github.com/moq-dev/moq/pull/11496): a 26%
Nightly regression on `track_fetch_budgets/history_16384/1` was host noise (the
timed write runs cache-cold after a 16,384-fetch setup; swole's 95% intervals
on the `history_16384` cells span ±25-40% while `history_0`'s span ±2%), and
proving it took a manual callgrind run on two Criterion builds. The write's
count is flat under `swole sim`, but Nightly's Instructions run skips the
target because `track_parallel_write` and the `parallel_write` helper spawn
writer threads.

Move `track_parallel_write` (and `parallel_write`, `shared_pool`, `WRITERS`)
into a shared threaded target, `rs/moq-net/benches/contended.rs` (as
`rs/kio/benches/contended.rs`), which `group.rs`'s threaded benches can join
later, with the same `required-features`. Add it beside `--bench track` in
`sh/gh/nightly.sh`'s `rust-track` group so Nightly keeps timing it (its series
restarts under the new name), and add `"moq-net track"` to `targets` in
`sh/rs/instructions.sh`. Confirm with `just rs instructions run --benchmarks
<file>` naming a few `track_fetch_budgets` cells, and time the whole target
under it, since its setups run seconds and the Instructions job counts one
benchmark at a time inside 120 minutes. The benches that read the wall clock
(`WallInstant`) count like the other targets that do
([repeatable counts](/quest/0.22.0/repeatable-instruction-counts.md)).

Public API: none. Wire: none.
