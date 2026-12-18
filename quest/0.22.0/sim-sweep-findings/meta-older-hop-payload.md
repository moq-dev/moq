# [S] Pull payload only across an older hop under adversarial schedules

## Goal

Fix the root cause of `lite::meta_tests::metadata_pulls_payload_only_across_an_older_hop` failing under adversarial `KIO_SIM_PROBE=1` schedules, retain a deterministic regression test for the violated invariant, and verify it passes under both `random` and `pct` schedules.

## Plan

Found while validating [moq-dev/moq#12312](https://github.com/moq-dev/moq/pull/12312) (filed in [moq-dev/moq#12338](https://github.com/moq-dev/moq/issues/12338)). Fails on `main` (`rs/moq-net/src/lite/meta_tests.rs:241`) under `KIO_SIM_PROBE=1` in roughly 3 of 40 random seeds, including:
- `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=7028323425447418382`
- `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=16706603296800571241`
- `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=17242635355142803390`

Replay using the [epic replay command](/quest/0.22.0/sim-sweep-findings/README.md) with `-E "test(metadata_pulls_payload_only_across_an_older_hop)"`.

Steps:
- Reproduce and minimize the failing interleaving across the older-hop metadata/payload pull path in `rs/moq-net/src/lite/`.
- Fix the underlying race or state-transition bug so metadata pulls payload only across the older hop regardless of task scheduling order.
- Retain a deterministic regression test and verify under both `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Related

- [#12338](https://github.com/moq-dev/moq/issues/12338) - closed by the [sim-sweep-findings README](/quest/0.22.0/sim-sweep-findings/README.md) once both sweep findings land
