# [S] Deny unmocked kio::clock::wall() reads in unit tests

## Goal

Make unit tests that resolve `kio::clock::wall()` to the unpaused host fallback (without an installed `Manual` clock, `Sim`, paused Tokio, or an explicit `kio::clock::host_time()` opt-out) fail under `just rs test`, closing the host-clock leak observed in 2/9 ablation replicates (`B3`, `C3`).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Turn the recurring unmocked `kio::clock::wall()` failure mode from the ablation into an automated test guard rather than prose (rejected: relying on `REVIEW.md` or `AGENTS.md` reminders).

Implementation guidance:

- `KIO_DENY_HOST_TIMERS=1` in `rs/kio/src/clock/runtime.rs` currently fails when a timer waits on the unpaused host clock without `host_time()` (while allowing paused Tokio, `Sim`, `Manual`, and `Deadlines`), but `kio::clock::wall()` still silently falls back to `SystemTime::now()` whenever it reaches the unpaused host path (for example in plain `#[test]` functions or inside a bare `Deadlines` queue with no installed wall clock).
- Extend `KIO_DENY_HOST_TIMERS=1` (or introduce a sibling `KIO_DENY_HOST_WALL=1` set alongside it in `rs/justfile`) so the guard triggers on the resolved wall-clock source (`runtime::runtime_wall()`'s unpaused host fallback) whenever the test has not opted in via `host_time()`. Keep paused Tokio (`#[tokio::test(start_paused = true)]`, e.g. `rs/moq-stats/src/produce.rs`), `Manual` (including a `Deadlines` queue with an installed `Manual` clock), and `Sim` eligible, while denying a bare `Deadlines` queue that falls through `rs/kio/src/clock/mod.rs` to the host wall clock; ensure the guard and `host_time()` opt-in also work when `kio`'s `runtime` feature is disabled.
- Audit any existing plain `#[test]` in the workspace that hits the new guard and migrate it to `#[kio::test]` / `Manual` / paused Tokio (or `host_time()` only where driving real sockets/processes).
- Add unit tests in `rs/kio` covering the unpaused host failure path (both plain `#[test]` and bare `Deadlines` queue) as well as the paused Tokio, `Manual`, `Sim`, and `host_time()` paths.

Public API: none (or additive env var in `kio` test harness). Wire: none.
