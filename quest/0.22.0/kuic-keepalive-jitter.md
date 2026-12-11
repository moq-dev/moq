# [S] Jitter kuic keep-alive PING timers to avoid post-stall lockstep bursts

## Goal

`kuic` adds bounded per-connection jitter to its `PathTimer::KeepAlive` schedule so a shared relay stall never synchronizes every idle connection's PINGs into permanent lockstep, while preserving the idle-timeout safety bound under asymmetric peer intervals.

Non-goals: changing QUIC wire formats or public `kuic` APIs.

## Plan

Follow-up of [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130), tracked in [moq-dev/moq#10171](https://github.com/moq-dev/moq/issues/10171).

Today `probe_interval`, `arm_keep_alive`, and `probe` (`rs/kuic/src/connection/mod.rs`) schedule each path's `PathTimer::KeepAlive` deterministically at `heard + interval` / `now + interval`. After a shared stall, thousands of idle connections fire PINGs in lockstep, spiking CPU and triggering ECN marks.

Steps:
- Jitter each connection's keep-alive interval deterministically/pseudo-randomly within a safe band that never pushes deferred-ACK gaps past the peer's idle-timeout margin (including asymmetric peer intervals).
- Add paused-clock unit tests in `rs/kuic` verifying that connections woken simultaneously after a shared stall de-synchronize their PING schedules while never exceeding the idle-timeout liveness bound.

Public API: none. Wire: none.

## Closes

- [#10171](https://github.com/moq-dev/moq/issues/10171)
