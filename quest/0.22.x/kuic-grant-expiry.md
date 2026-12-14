# [M] Expire kuic admission grants by liveness, not credit-event count

## Goal

A kuic writer woken with a grant of connection credit keeps it until it polls, even when the driver
handles several ACKs or `MAX_DATA` frames before the writer's task runs, and a grant whose writer gave
up never strands credit, even on a connection with nothing in flight to produce another credit event.

Found by [moq-dev/moq#11411](https://github.com/moq-dev/moq/pull/11411): an unpolled grant lapses
after two credit events (an ACK frame, a `MAX_DATA`, a send window change, or a qmux record). A batched
driver can revoke a live writer's grant, and a `MAX_DATA`-exhausted connection with nothing in flight
never revokes a dead writer's.

## Plan

Decided 2026-12-13 (maintainer, [moq-dev/moq#11626](https://github.com/moq-dev/moq/pull/11626#issuecomment-7684592679)): ✅ measure first as a gate, then expire grants by a deadline from `now` bounding local executor scheduling latency with a connection-timer check where credit settles, keeping all public `kuic` signatures intact under `phase = "additive"` (rejected: per-driver-turn expiry, which stays framing-coupled and leaves idle stalls open; keeping the 2-credit-event count).

1. **Measure first (gate)**: Count how often a grant lapses before its writer polls under batched `moq-tokio`, `moq-uring`, and `qmux` workloads (covering both `MAX_DATA` and `send_window` saturation). Use the measurement to choose the local-scheduling TTL and decide what driver timer-rearming changes are warranted.
2. **Deadline-based expiry within constraints**:
   - Keep all public `kuic` signatures unchanged under `phase = "additive"`; date grants from `now` (never a cached stale timestamp) without stranding credit on idle `MAX_DATA`-exhausted connections or deadlocking late-arriving waiters behind a dead grant.
   - Avoid unnecessary timer-wheel churn on single-writer saturated connections.
   - Cover both QUIC and QMux (`moq-tokio`, `moq-uring`, and `qmux`) and extend admission tests (including `grants_never_strand_credit`) for batched credit events, late-arriving waiters behind dead grants, and idle `MAX_DATA`-exhausted reclamation.

Public API: none. Wire: none.
