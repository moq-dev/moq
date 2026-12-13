# [M] Model a window span's start resolution as one enum

## Goal

`Span` in `rs/moq-net/src/model/subscription/window.rs` and its mirror in `js/net/src/window.ts` track where a range's start stands with two parallel fields, `waiting: bool` and `looking: Option<Looking>`. Since [moq-dev/moq#11539](https://github.com/moq-dev/moq/pull/11539), all four combinations occur: placed, waiting on a group, looking up, and waiting while looking up from floor 0 on an empty track. Collapse them into one enum (Rust) and one discriminated union (JS) whose variants carry their data, so `place_range`, `start_span`, `start_waiting`, `found`, `reads`, `count`, and `uncount` each match once and invalid states (such as waiting with a nonzero floor) can't be represented. This follows `AGENTS.md`'s lifecycle rule.

Non-goals: changing behavior. The window's fast-vs-blind differential proptest and the existing time-start tests must pass unchanged.

## Plan

- Rust: replace `Span::waiting` and `Span::looking` with e.g. `Start { Placed, Waiting { looking: bool }, Looking(Looking) }`, where a waiting lookup is always at the span's anchor with floor 0; derive `waits_on` and `looking` membership from it.
- JS: mirror it as a union on `Span` in `js/net/src/window.ts`.
