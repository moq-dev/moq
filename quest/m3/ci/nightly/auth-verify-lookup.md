# [S] moq-auth's key lookup regains its 12-04 speed

## Goal

`verify/stage/lookup/256` in `rs/moq-auth/benches/verify.rs` returns to its
12-04 speed, or the PR accepts the slowdown with a measured reason, so the next
`Nightly (Rust supplemental benchmarks)` reports no regression here.

## Plan

Found in Nightly [47539293240](https://github.com/moq-dev/moq/actions/runs/47539293240)
(`8cdf41b658`): +14.5% over 3 rounds (351 ns to 402 ns in round 3), paired
against `01c79c6a8a`. The only moq-auth change in the window is
[moq-dev/moq#10684](https://github.com/moq-dev/moq/pull/10684) (`da99af2570`,
semver fences), which made `jsonwebtoken::Algorithm` conversion a crate-private
`Algorithm::jwt`, changed `key.rs`, `request.rs`, and `refusal.rs`, and edited
the bench itself. Each side builds its own bench, so first check whether the
bench change alone moves the cell. Then bisect the source change by
instruction counts. `just rs instructions` covers only moq-auth's `jwt` target
(`sh/rs/instructions.sh`), so count this one directly: run the `verify` bench
with `VERIFY_CASE=verify/stage/lookup/256 VERIFY_ITERATIONS=<n>`, which skips
Criterion and runs the case exactly `n` times, under `perf stat -e
instructions` (see the `verify` section of [the bench README](/bench/README.md)).
Then fix or accept with numbers.

Public API: none. Wire: none.
