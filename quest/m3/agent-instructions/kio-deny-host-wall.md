# [S] Deny unmocked kio::clock::wall() reads in unit tests

## Goal

Make unit tests that call `kio::clock::wall()` without an installed simulated or manual clock (or an explicit `kio::clock::host_time()` opt-out) panic under `just rs test`, closing the host-clock leak observed in 2/9 ablation replicates (`B3`, `C3`).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Turn the recurring unmocked `kio::clock::wall()` failure mode from the ablation into an automated test guard rather than prose (rejected: relying on `REVIEW.md` or `AGENTS.md` reminders).

Implementation guidance:

- `KIO_DENY_HOST_TIMERS=1` in `rs/kio/src/clock/runtime.rs` currently panics when a timer waits on the host clock without `host_time()`, but `kio::clock::wall()` still silently falls back to `SystemTime::now()` in plain `#[test]` functions.
- Extend `KIO_DENY_HOST_TIMERS=1` (or introduce a sibling `KIO_DENY_HOST_WALL=1` set alongside it in `rs/justfile`) so `kio::clock::wall()` panics when no `Manual`/`Sim` clock is installed and the test has not opted in via `host_time()`.
- Audit any existing plain `#[test]` in the workspace that hits the new guard and migrate it to `#[kio::test]` / `Manual` (or `host_time()` only where driving real sockets/processes).
- Add unit tests in `rs/kio` covering both the panic path and the `Manual`/`Sim`/`host_time()` opt-in paths.

Public API: none (or additive env var in `kio` test harness). Wire: none.
