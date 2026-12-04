# [S] Deny unmocked kio::clock::wall() reads in unit tests

## Goal

Make unit tests that call `kio::clock::wall()` on the unpaused host fallback (without `Manual`, `Sim`, `Deadlines`, paused Tokio, or an explicit `kio::clock::host_time()` opt-out) fail under `just rs test`, closing the host-clock leak observed in 2/9 ablation replicates (`B3`, `C3`).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Turn the recurring unmocked `kio::clock::wall()` failure mode from the ablation into an automated test guard rather than prose (rejected: relying on `REVIEW.md` or `AGENTS.md` reminders).

Implementation guidance:

- `KIO_DENY_HOST_TIMERS=1` in `rs/kio/src/clock/runtime.rs` currently fails when a timer waits on the unpaused host clock without `host_time()` (while allowing paused Tokio, `Sim`, `Manual`, and `Deadlines`), but `kio::clock::wall()` still silently falls back to `SystemTime::now()` on the unpaused host path (for example in plain `#[test]` functions).
- Extend `KIO_DENY_HOST_TIMERS=1` (or introduce a sibling `KIO_DENY_HOST_WALL=1` set alongside it in `rs/justfile`) so `kio::clock::wall()` fails only on the unpaused host fallback when the test has not opted in via `host_time()`. Keep paused Tokio (`#[tokio::test(start_paused = true)]`, e.g. `rs/moq-stats/src/produce.rs`), `Manual`, `Sim`, and `Deadlines` eligible, and ensure the guard and `host_time()` opt-in also work when `kio`'s `runtime` feature is disabled.
- Audit any existing plain `#[test]` in the workspace that hits the new guard and migrate it to `#[kio::test]` / `Manual` / paused Tokio (or `host_time()` only where driving real sockets/processes).
- Add unit tests in `rs/kio` covering the unpaused host failure path as well as the paused Tokio, `Manual`, `Sim`, and `host_time()` paths.

Public API: none (or additive env var in `kio` test harness). Wire: none.
