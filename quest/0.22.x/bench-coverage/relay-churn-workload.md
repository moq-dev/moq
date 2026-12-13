# [M] Add a skewed-fanout and churn relay workload to moq-bench

## Goal

`rs/moq-bench` supports skewed/Zipf subscriber fanout, bursty lossless tracks
with `FETCH` gap recovery, continuous broadcast lifetime/rejoin churn, and
separate ramp-phase vs steady-state group-loss reporting, shipped as
`bench/workloads/churn.toml` for local `just bench-relay` and
`just bench-profile` (CPU, lock-wait, jemalloc heap) runs.

Non-goals: wiring real-socket load workloads into Nightly CI, or changing
existing `video`, `fanout`, `chat`, or `audio` workload shapes.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ add a real-socket
skewed-churn workload to `moq-bench` and `bench/workloads/` for local relay
comparison and profiling, staying out of Nightly (deterministic virtual-time
sim benches own Nightly regression detection).

Current `bench/workloads/*.toml` shapes are static, uniform, and churn-free,
so `just bench-profile` cannot capture real-relay CPU, lock contention, or
jemalloc teardown retention under realistic multi-tenant traffic.

Implementation steps:

- **Extend `rs/moq-bench` config & driver (`config.rs`, `connection.rs`,
  `stats.rs`):**
  - Support weighted fanout distributions (e.g., many broadcasts with 0-1
    subscribers alongside hot broadcasts) seeded deterministically so base vs
    head `just bench-relay` runs offer identical traffic.
  - Support per-class broadcast lifetime (withdraw and recreate under a fresh
    name) and subscriber leave/rejoin intervals.
  - Support bursty lossless tracks (e.g., chat/control bursts with active
    `FETCH` recovery and a gap failure assertion on the lossless class).
  - Report ramp-phase confirmed group loss separately from steady-state
    window loss in `summary.json`.
- **Add `bench/workloads/churn.toml`:** combines skewed media broadcasts
  (video+audio with churn) and bursty lossless small-group broadcasts on a
  single workload sized for a local workstation.
- **Integrate with `bench/run.sh` and `bench/profile.py`:** allow running
  `just bench-profile "cpu lock heap" churn ...` and optional selection in
  `just bench-relay` without altering existing default comparison tables
  unless requested (verify teardown heap snapshot clears cleanly after churn).
- Add unit tests in `rs/moq-bench` covering seeded fanout distribution,
  churn lifecycle, and ramp vs steady-state loss separation.

Public API: none. Wire: none.

## Related

- [Separate catch-up join age and measure delta-frame latency in moq-bench](/quest/m4/bench-latency-accounting.md) - touches `rs/moq-bench/src/connection.rs` and `stats.rs`
- [moq-bench pins the instances it measures](/quest/parked/bench-epoch-pin.md) - avoids instance collision during churned broadcast names
