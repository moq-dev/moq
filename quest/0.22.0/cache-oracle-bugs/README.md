# Fix moq-net cache-oracle transparency and protocol regressions

## Goal

Clear the 30 cache-oracle regressions filed in [#14198](https://github.com/moq-dev/moq/issues/14198)-[#14203](https://github.com/moq-dev/moq/issues/14203), together with the successor-arrival regression in [#14261](https://github.com/moq-dev/moq/issues/14261), from the cache oracle ([PR #14144](https://github.com/moq-dev/moq/pull/14144)) so every case passes across direct, cold-relay, and warm-relay reads and leaves `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs`.

## Plan

The 30 regressions split by root cause into 5 child quests under this epic (28 cases) plus [#14203](https://github.com/moq-dev/moq/issues/14203) (2 cases) folded into [reopen-folded-old-groups](/quest/0.22.0/reopen-folded-old-groups.md). The separate successor-arrival regression in [#14261](https://github.com/moq-dev/moq/issues/14261) was fixed by [#14351](https://github.com/moq-dev/moq/pull/14351):

1. [#14272](https://github.com/moq-dev/moq/pull/14272) covers the 6 cases of reads stalling or missing held groups beside an unplaced subscription or fetch.
2. [#14275](https://github.com/moq-dev/moq/pull/14275) covers the 4 cases of reads hanging or losing verdicts across route replacement.
3. [warm-relay-max-age](/quest/0.22.0/cache-oracle-bugs/warm-relay-max-age.md) (`[M]`, 6 cases, 4 remaining): warm relays serving groups past their max age or hanging on fetches (`track/producer.rs`, `state/expiry.rs`).
4. [start-placement](/quest/0.22.0/cache-oracle-bugs/start-placement.md) (`[L]`, 9 cases): placing `Time`, `Oldest`, and `Live` starts across Rust, JS (`js/net`), and `drafts/draft-lcurley-moq-lite.md` (with the settled 2026-12-25 rule dropping `Joined`-answer-places-`Time`).
5. [#14306](https://github.com/moq-dev/moq/pull/14306) covers the 3 cases of naming given-up groups once with the right cause (`lite/publisher/run.rs`, `miss.rs`).
6. [#14351](https://github.com/moq-dev/moq/pull/14351) covers the 1 case of a relay forgetting when a whole successor first arrived once its track copy was recreated.

Suggested execution order to minimize merge conflicts on shared `miss.rs` and `lite/publisher/run.rs` files:

- Run [warm-relay-max-age](/quest/0.22.0/cache-oracle-bugs/warm-relay-max-age.md) in parallel with [start-placement](/quest/0.22.0/cache-oracle-bugs/start-placement.md).

Each child removes its own cases from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs`.

## Related

- [Reopen folded OLD runs and floor-skipped groups when widening Max Delay](/quest/0.22.0/reopen-folded-old-groups.md) - absorbs the 2 widening regressions from [#14203](https://github.com/moq-dev/moq/issues/14203)
