# Fix moq-net cache-oracle transparency and protocol regressions

## Goal

Clear the 33 cache-oracle regressions filed in [#14198](https://github.com/moq-dev/moq/issues/14198)-[#14203](https://github.com/moq-dev/moq/issues/14203) from [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) ([PR #14144](https://github.com/moq-dev/moq/pull/14144)) so every case passes across direct, cold-relay, and warm-relay reads and leaves `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs`.

## Plan

The 33 regressions split cleanly by root-cause subsystem into 5 child quests under this epic (31 cases) plus [#14203](https://github.com/moq-dev/moq/issues/14203) (2 cases) folded into [reopen-folded-old-groups](/quest/0.22.0/reopen-folded-old-groups.md):

1. [unplaced-read-interference](/quest/0.22.0/cache-oracle-bugs/unplaced-read-interference.md) (`[M]`, 6 cases): reads beside a subscription or fetch whose start is not placed yet (`state/lifecycle.rs`, `lite/subscriber/subscribe.rs`, `miss.rs`).
2. [route-handover-verdicts](/quest/0.22.0/cache-oracle-bugs/route-handover-verdicts.md) (`[M]`, 4 cases): reads hanging or losing verdicts across route replacement/handover (`origin/front.rs`, `resume/reader.rs`).
3. [warm-relay-max-age](/quest/0.22.0/cache-oracle-bugs/warm-relay-max-age.md) (`[M]`, 6 cases): warm relays serving groups past their max age or hanging on fetches (`track/producer.rs`, `state/expiry.rs`).
4. [start-placement](/quest/0.22.0/cache-oracle-bugs/start-placement.md) (`[L]`, 9 cases): placing `Time`, `Oldest`, and `Live` starts across Rust, JS (`js/net`), and `drafts/draft-lcurley-moq-lite.md` (with the settled 2026-12-25 rule dropping `Joined`-answer-places-`Time`).
5. [given-up-group-verdicts](/quest/0.22.0/cache-oracle-bugs/given-up-group-verdicts.md) (`[M]`, 6 cases): naming given-up groups once with the right cause (`lite/publisher/run.rs`, `miss.rs`).

Suggested execution order to minimize merge conflicts on shared `miss.rs` and `lite/publisher/run.rs` files:

- Sequence [unplaced-read-interference](/quest/0.22.0/cache-oracle-bugs/unplaced-read-interference.md) -> [given-up-group-verdicts](/quest/0.22.0/cache-oracle-bugs/given-up-group-verdicts.md) -> [start-placement](/quest/0.22.0/cache-oracle-bugs/start-placement.md).
- Run [route-handover-verdicts](/quest/0.22.0/cache-oracle-bugs/route-handover-verdicts.md) and [warm-relay-max-age](/quest/0.22.0/cache-oracle-bugs/warm-relay-max-age.md) in parallel with that chain.

Each child removes its own cases from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs` once [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) lands.

## Related

- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - lands the oracle harness and `KNOWN` case list
- [Reopen folded OLD runs and floor-skipped groups when widening Max Delay](/quest/0.22.0/reopen-folded-old-groups.md) - absorbs the 2 widening regressions from [#14203](https://github.com/moq-dev/moq/issues/14203)
- [Enforce Max Age on refetched time-keyed groups and cold copies](/quest/0.22.0/max-age-refetch-and-cold-copy.md) - removes `live_join_on_a_cold_copy` from `KNOWN`
- [Replay moq-net cache-oracle cases against the @moq/net reader](/quest/0.22.0/js-net-oracle-case-replay.md) - replays the shared `vectors/cache-oracle/cases/` corpus in `@moq/net`
