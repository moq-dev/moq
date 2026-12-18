# [S] Yield while writing a cached standalone IETF fetch under adversarial schedules

## Goal

Fix the root cause of `ietf::publisher::serve_tests::a_cached_standalone_fetch_yields_while_writing` failing under adversarial `KIO_SIM_PROBE=1` schedules, retain a deterministic regression test for the violated invariant, and verify it passes under both `random` and `pct` schedules.

## Plan

Found while validating [moq-dev/moq#12312](https://github.com/moq-dev/moq/pull/12312) (filed in [moq-dev/moq#12338](https://github.com/moq-dev/moq/issues/12338)). Fails on `main` (`rs/moq-net/src/ietf/publisher/serve_tests.rs:4748`) under `KIO_SIM_PROBE=1` with:
- `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=17083238062023341391`

Replay using the [epic replay command](/quest/0.22.0/sim-sweep-findings/README.md) with `-E "test(a_cached_standalone_fetch_yields_while_writing)"`.

Steps:
- Reproduce and minimize the failing interleaving in `rs/moq-net/src/ietf/publisher/` for cached standalone fetch writes.
- Fix the underlying scheduling or yield-accounting bug while preserving cooperative yielding during cached standalone fetch writes.
- Retain a deterministic regression test and verify under both `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Related

- [#12338](https://github.com/moq-dev/moq/issues/12338) - closed by the [sim-sweep-findings README](/quest/0.22.0/sim-sweep-findings/README.md) once both sweep findings land
