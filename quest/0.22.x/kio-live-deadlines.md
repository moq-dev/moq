# [S] Add a live-host-clock ambient deadline context to kio

## Goal

`kio::clock` provides a dedicated ambient deadline context for single-threaded hosts running their own event loops (such as `kixel-ai/rust2`'s WASM web binding, Android `Handler`, or GUI loops) that reads the host monotonic clock live in `clock::now()` and signals earliest-deadline changes via `kio::Waiter` (`park` / `next` / `fire`), letting embedders enter it once and drop per-call `advance()` and `next()` polling while keeping `Deadlines` strictly caller-driven.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import`): ✅ add a separate live-host-clock deadline context in `kio::clock` using `kio::Waiter` (`park` + `next` + `fire`), matching `Deadlines`, coalescing multi-timer bursts, and avoiding callback re-entrancy (rejected: push callback `Fn(Option<Instant>)`; closing and keeping per-call host wrappers).

- Keep `kio::clock::Deadlines` unchanged as the caller-driven queue (`moq-uring` and deterministic tests depend on once-per-turn `advance(now)`).
- Add the new live-clock deadline context in `rs/kio/src/clock/` (note `kio` is listed in `version.json` `exemptions.rust`):
  - `enter()` installs it as the thread's ambient clock (nesting cleanly with `Deadlines::enter()` drop-order checks) so `clock::now()` reads the live host monotonic clock directly without calling `advance()`, and `clock::sleep` / `sleep_until` arm deadlines on it without panicking when `feature = "runtime"` is off.
  - `park(&waiter) -> Option<Instant>` registers `waiter` and returns the earliest armed deadline, waking `waiter` once when a newly armed deadline becomes earlier (coalescing bursts until re-parked; handle already-elapsed deadlines immediately and define disarm/cancel behavior cleanly).
  - `next() -> Option<Instant>` inspects the earliest armed deadline without registering, and `fire()` (or `advance()`-free due sweep) reads live host `now` and wakes every deadline at or before it.
  - Ensure host-clock / host-timer guard env vars (`KIO_DENY_HOST_TIMERS`, `KIO_DENY_HOST_WALL`) interact consistently with `rs/kio/src/clock/runtime.rs`.
- Add unit tests covering live `clock::now()` reads, `sleep`/`sleep_until` without `feature = "runtime"`, earliest-deadline waking, multi-timer burst coalescing, firing due timers, disarming/dropping timers, and nested `enter()` drop ordering.

Public API: additive (live-host-clock deadline context in `kio::clock`). Wire: none.

## Closes

- [#11402](https://github.com/moq-dev/moq/issues/11402)
