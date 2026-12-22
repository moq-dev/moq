# [M] Stop re-polling the idle half of a viewer's session on every frame

## Goal

A session that only publishes to a viewer no longer polls its receive side, auth and supervisor each time a frame is delivered. Every change that can give one of them work still wakes it.

Non-goals: changing wire protocols or public API; the delivery path itself (owned by the [fast-path spike](/quest/0.22.x/relay-fast-path-spike.md)).

## Plan

Decided 2026-12-21 (maintainer, repository audit): ✅ run this and the [join wake](/quest/0.22.x/join-wake.md) before other relay performance work, since both are small and measured (rejected: keeping the earlier order, which starts with track lock contention).

- Gate the polls in `rs/moq-net/src/lite/session.rs` and `rs/moq-net/src/driver.rs` with the existing `util::Idle` helper. A throwaway build that did this cut CPU per frame by 7 to 12% and instructions by 5 to 9% across `chat` and `fanout` at 2 and 16 workers (Ryzen 9 9950X, 5 alternating rounds, shared host).
- The risk is a lost wake: a change that notifies nobody must disarm the gate. List each source of work for the gated half, and check with `klaw` that none is stranded, with a mutant that skips one disarm failing the check.
- Compare `just bench-profile instructions` on `chat` and `fanout` at 2 and 16 workers with `origin/main`.

Public API: none. Wire: none.

## Closes

- [#12915](https://github.com/moq-dev/moq/issues/12915)

## Related

- [Cut relay per-session join CPU](/quest/m4/perf/session-join-cost.md) - trims the same driver polls at session start
