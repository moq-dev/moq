# [XS] Fix route_acceptance primary-return flake under random simulator schedule

## Goal

`moq-net::integration route_acceptance::a_primary_that_fails_and_returns_takes_every_relay_back` passes across random simulator schedules (`KIO_SIM_SCHEDULE=random`), not only the default FIFO schedule.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10855](https://github.com/moq-dev/moq/issues/10855) (auto-planned per the standing flake rule).

Root cause verified on `main`: in `rs/moq-net/tests/integration/route_acceptance.rs:495-563`, before `cut(&p_a)` every route relay `C` holds crosses `p_a` (`B` does not advertise its unselected cost-4 backup while `A` is active). When `A` sends DEAD to both `B` and `C` at `t = 0`, if `C` processes `A`'s DEAD before `B` advertises its backup, `C` briefly emits `Update { available: false, at: 0 }` before `Update { available: true, cost: 5, at: 0 }`. Lines 534-542 assert `seen.iter().all(|s| s.available)` and `seen[0].cost == backup`, whereas `a_ring_moves_at_once_to_a_backup_through_the_far_end` (`route_acceptance.rs:252-258`) already permits a `t = 0` transient update for the same 2-hop relay case.

Fix:
- Reproduce with `KIO_SIM_SEED=1 KIO_SIM_SCHEDULE=random cargo nextest run -p moq-net --all-features --test integration route_acceptance::a_primary_that_fails` (and seeds 1..20).
- Confirm no real routing bug exists, then align `C`'s `t = 0` assertion with the exact same-instant convergence semantics used in `route_acceptance.rs:252-258` while keeping `B`'s direct-backup assertion strict.

Public API: none. Wire: none.

## Closes

- [#10855](https://github.com/moq-dev/moq/issues/10855)
