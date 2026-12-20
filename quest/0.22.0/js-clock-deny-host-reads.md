# [M] Fail Bun unit tests on unmocked ambient host-clock reads

## Goal

Bun unit tests across all `@moq/clock`-preloaded JS packages fail immediately on unmocked ambient host-clock reads (`host.now()`, `host.wall()`, `host.origin()`, including via `Clock.current()`) unless they install a `Manual` clock or opt in with `hostTime()`, updating existing tests that hit the guard. Non-goals: preloading a frozen `Manual` clock by default, weakening existing timer guards, or changing production runtime behavior.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12606](https://github.com/moq-dev/moq/issues/12606)): ✅ fail on `host.now()`, `host.wall()`, and `host.origin()` (rejected: `wall()`/`origin()` only, which misses monotonic `MAX_AGE` flakes; preloading a frozen `Manual` clock by default; keeping timer-only guard).

Background: after [moq-dev/moq#10633](https://github.com/moq-dev/moq/pull/10633) introduced a 20 ms datagram `MAX_AGE` on the captured ambient clock, three JS test files flaked under host load because they lacked `Manual` ([moq-dev/moq#12240](https://github.com/moq-dev/moq/pull/12240), [moq-dev/moq#12243](https://github.com/moq-dev/moq/pull/12243), [moq-dev/moq#12430](https://github.com/moq-dev/moq/pull/12430)). Rust closed the analogous gap with `KIO_DENY_HOST_WALL=1` in [moq-dev/moq#11660](https://github.com/moq-dev/moq/pull/11660).

- Extend `js/clock/src/host.ts` and `js/clock/src/preload.ts` to check `guard.test` (`guard.test && !guard.test.real`) inside `host.now()`, `host.wall()`, and `host.origin()` (which also catches captured `Clock.current()` reads), throwing an actionable error directing callers to install a `Manual` clock or call `hostTime()`. Keep `host.arm`'s internal clock check working cleanly with `hostTime()`.
- Run the JS unit test suite across all 17 `@moq/clock`-preloaded workspaces (`js/*/bunfig.toml`) and update every existing test that hits the guard to install `Manual` (for pure unit tests) or opt in with `hostTime()` (for tests exercising real sockets, devices, or processes).
- Add unit tests in `js/clock` verifying `host.now()`, `host.wall()`, `host.origin()`, and captured `Clock.current()` reads fail under the preload guard, while ambient reads (`now()`, `wall()`, `origin()`, and `Clock.current()` captured after installation) pass under `Manual`, and both direct and ambient reads pass under `hostTime()`.

Public API: none (test preload guard only). Wire: none.

## Closes

- [#12606](https://github.com/moq-dev/moq/issues/12606)
