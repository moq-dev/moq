# [M] Fix Nightly relay TSan closing_a_cluster_closes_its_lan_dials timeout

## Goal

Identify and fix the dial, announcement, or shutdown lifecycle stall that causes `cluster::tests::closing_a_cluster_closes_its_lan_dials` to time out waiting for `from-dialer` under `just rs tsan relay` even with serialized execution, without increasing the 10 s deadline or adding retries.

Non-goals: raising `TIMEOUT` in `rs/moq-relay/src/cluster.rs`, adding retries, or excluding `closing_a_cluster_closes_its_lan_dials` from `sh/rs/tsan.sh`.

## Plan

Imported 2026-12-20 from [moq-dev/moq#12775](https://github.com/moq-dev/moq/issues/12775) (active red Nightly release-check failure in [run 50628006375](https://github.com/moq-dev/moq/actions/runs/50628006375/job/156220204881)). Placed in `0` per [questline](/quest/README.md) because `Tests (rs tsan relay)` is a release-check member in [release-checks.md](/quest/0.22.0/ci/release-checks.md) (and [nightly/README.md](/quest/0.22.0/ci/nightly/README.md) carries `## Waiting` and `## Required`, which would block children placed beneath it).

Observed failure: `closing_a_cluster_closes_its_lan_dials` timed out after 10 s at `rs/moq-relay/src/cluster.rs:6485` (`timed out waiting for from-dialer`) on the scheduled head that already includes [moq-dev/moq#12564](https://github.com/moq-dev/moq/pull/12564) (`--test-threads 1` in `sh/rs/tsan.sh:51-52`, which closed [#12367](https://github.com/moq-dev/moq/issues/12367)). Because relay TSan tests already run one process at a time, cross-test oversubscription alone does not explain the stall.

Approach:

1. Reproduce under `just rs tsan relay` (and targeted iterations of `closing_a_cluster_closes_its_lan_dials` under `sh/rs/tsan.sh`, pinned to 4 vCPUs via `taskset` if needed; never load host CPU) with tracing across the listener, `Connection::run`, `supervise_remote`, and origin route announcements (`rs/moq-relay/src/cluster.rs:6412-6506`).
2. Identify why the listener's `node.origin.consume().routes()` never receives the active `from-dialer` announcement within 10 s (for example, a race in listener/accept startup, LAN credential auth, `supervise_remote` dialing on the single-worker `runtime`, handshake/session setup under TSan, or route announcement delivery).
3. Fix the demonstrated lifecycle or announcement-delivery bug without relaxing the 10 s deadline or masking with retries, and add a deterministic regression test (failing before the fix, passing after).
4. Verify repeated runs of `just rs tsan relay` pass cleanly with zero timeouts and zero TSan reports.

Public API: none. Wire: none.

## Hosts

- linux - `sh/rs/tsan.sh` runs Linux x86_64 TSan
- x86_64 - reproduces the hosted x86_64 TSan runner behavior

## Closes

- [#12775](https://github.com/moq-dev/moq/issues/12775)

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - includes `Tests (rs tsan relay)` as a release-gating member
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - Nightly triage tracking this failure
