# m4: later work, lower priority

## Goal

Work that follows the next breaking release with nobody waiting on it yet:
benchmarks, performance optimizations, speculative tooling, conditions on outside
parties that only later work needs, and features only a downstream deployment's
later plans need. Active correctness, verification, fuzzing, simulation, and UX
quality quests live in [m3](/quest/m3/README.md) (sorting into m1 internal after
the `0.22.0` cut).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works and milestone consistency): ✅ active correctness, formal verification, fuzzing, simulation, and UX quality quests moved to [m3](/quest/m3/README.md) so patch-safe verification runs first in `m1` after the `0.22.0` cut rather than stalling behind an entire breaking cycle here. At the `0.22.0` cut, this milestone becomes the later-cycle bucket (holding `/quest/m4/cycle-cut.md` and sorting its other quests by kind, clamped by `Required` prerequisites, into `m1` internal / `m2` additive public API / `m3` breaking API and wire changes at the next cycle cut), while `m5` remains the deferred bucket. See [quest/README.md](/quest/README.md) and [the release cut procedure](/quest/m3/release/cut.md).

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit of [moq-dev/moq#11091](https://github.com/moq-dev/moq/pull/11091)): ✅ deleted `lite-tail-drop-count.md` and `announce-interest-memory.md`, accepting that legacy `lite-05`/`06` `ANNOUNCE_PLEASE` and `moq-transport` `SUBSCRIBE_NAMESPACE` interest streams stay bounded only by QUIC stream credit (each holding its own origin cursor) until legacy serving retires, rather than adding temporary caps or public `session::Limits` churn here (rejected: an internal interest-stream cap; keeping both quests).

Decided 2026-11-13 (maintainer, /quest-plan): this milestone requires the
[release cut](/quest/m3/release/cut.md), so until it lands spare capacity goes
to m0 to m3 (rejected:
requiring m0, m1, and m2, which lifts only when they empty, and m0 rarely
does; also gating m3, which holds the cut). The cut's PR deletes the cut
quest, which lifts this gate for good: from then on m4 holds each cycle's
wire cut, which it can't require. Live internal perf, benchmark, `io_uring`,
simulation, and video-quality quests from the deleted `m9` lab milestone joined
here on 2026-11-26.

Current rule (updated 2026-12-04, see [the release cut procedure](/quest/m3/release/cut.md)):
after the `0.22.0` cut, m4 holds the cycle cut (`/quest/m4/cycle-cut.md`) and later-cycle
work behind it, and shifts only at a cycle cut, which sorts its other quests by kind
(clamped so no quest lands earlier than its latest `Required` prerequisite) into m1
(internal), m2 (additive public API), and m3 (breaking API and wire changes), leaving m4
empty for the next later cycle while m5 stays the deferred bucket (no m6). A quest here
that gains a consumer moves to the active cycle's matching milestone; one that loses its
last reason moves to m5 or is deleted. The entries below are history.

Decided 2026-11-05 (maintainer, milestone re-cut): the lower half of the old
m2 ("later work"), as [m3](/quest/m3/README.md) describes. After each cut
m4's quests move to m3 and m4 starts empty. A quest here that gains a
consumer moves to m3; one that loses its last reason moves to m5 or is
deleted.

## Required

- [Release cut](/quest/m3/release/cut.md) - the cut lands before this milestone's work starts
