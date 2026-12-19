# [M] An idle session's auth state holds compact inline structures

## Goal

Shrink an idle relay connection's auth heap footprint (~19.1 KiB/conn today) by replacing sparse per-session B-trees (`tally::Counts` and related auth maps/vecs) and boxed shared/lease overhead in `moq-net` and `moq-relay` with compact single-entry/inline structures, verified with before/after jemalloc heap diffs on the idle-connection workload.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12382](https://github.com/moq-dev/moq/issues/12382) (follow-up from [moq-dev/moq#12283](https://github.com/moq-dev/moq/pull/12283)).

Baseline measured 2026-12-16 on Linux aarch64 (2,000 idle `moq-bench` connections over WebTransport with `[auth] public = ""`, `--profile profiling --features jemalloc`, `MALLOC_CONF=prof:true,prof_active:true,lg_prof_sample:12`, diffed before load vs steady state):

- `rs/moq-net/src/auth/tally.rs` (`Counts::replace`, `Members::from`, `intersect`, `clone`): **8.3 KiB/conn** (8 sparse B-trees/vecs per session on single-entry collections).
- `rs/moq-net/src/auth.rs` (`lite::session::start`, `Link::attach`, `Scoped::issue`): **3.6 KiB/conn**.
- `kio::Shared` for `auth::State`, `lease::State`, `auth::Issue`: **1.7 KiB/conn**.
- `rs/moq-relay/src/auth.rs` (`Lease::preparing`) + `rs/moq-relay/src/auth/refresh.rs` (`Refresh::insert`): **1.8 KiB/conn**.
- Other auth overhead: ~3.7 KiB/conn (**19.1 KiB/conn** total, now the largest single layer after QUIC).

Guidance:

- Replace sparse one-entry B-trees/vecs in `moq-net/src/auth/tally.rs` (`Counts`/`Members`) and per-session auth/refresh maps (`auth::State`, `Refresh::credentials`, `Scoped::issue`, `Lease::preparing`) with compact inline/single-entry representations that spill to heap collections only when multiple entries exist, and eliminate redundant `kio::Shared` / boxed allocations on the idle path.
- Keep all auth refresh, revalidation, attachment, and lease semantics intact.
- Measure before and after with jemalloc heap diffs on the idle-connection workload (matching `quest/0.22.x/idle-conn-memory/README.md` or the 2,000-connection baseline above) and update the epic README's Auth row when landing.

Public API: none. Wire: none.

## Closes

- [#12382](https://github.com/moq-dev/moq/issues/12382)
