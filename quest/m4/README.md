# m4: later work, lower priority

## Goal

Work that follows the next breaking release with nobody waiting on it yet:
benchmarks, performance optimizations, speculative tooling, conditions on outside
parties that only later work needs, and features only a downstream deployment's
later plans need. Active correctness, verification, fuzzing, simulation, and UX
quality quests live in [m3](/quest/m3/README.md) (sorting into m1 internal after
the `0.22.0` cut).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works and milestone consistency): ✅ active correctness, formal verification, fuzzing, simulation, and UX quality quests moved to [m3](/quest/m3/README.md) so patch-safe verification runs first in `m1` after the `0.22.0` cut rather than stalling behind an entire breaking cycle here. At the `0.22.0` cut, this milestone becomes the later-cycle bucket (holding the cycle's breaking cut and sorting into `m1` internal / `m2` additive / `m3` breaking at the next cycle cut), while `m5` remains the deferred bucket. See [quest/README.md](/quest/README.md).

Decided 2026-11-13 (maintainer, /quest-plan): this milestone requires the
[release cut](/quest/m3/release/cut.md), so until it lands spare capacity goes
to m0 to m3 (rejected:
requiring m0, m1, and m2, which lifts only when they empty, and m0 rarely
does; also gating m3, which holds the cut). The cut's PR deletes the cut
quest, which lifts this gate for good: from then on m4 holds each cycle's
wire cut, which it can't require. Live internal perf, benchmark, `io_uring`,
simulation, and video-quality quests from the deleted `m9` lab milestone joined
here on 2026-11-26.

Current rule: m4 holds the wire cut and the work behind it, and moves only
at a wire cut, whose shift sorts its other quests by kind into m1 (additive),
m2 (API breaks) and m3 (wire changes) and brings m5's quests in. It does not
empty after every cut. A quest here that gains a consumer moves to m3; one
that loses its last reason moves to the deferred milestone (m5 now, m6
after the `0.22.0` cut) or is deleted. The entries below are history.

Decided 2026-11-05 (maintainer, milestone re-cut): the lower half of the old
m2 ("later work"), as [m3](/quest/m3/README.md) describes. After each cut
m4's quests move to m3 and m4 starts empty. A quest here that gains a
consumer moves to m3; one that loses its last reason moves to m5 or is
deleted.

## Required

- [Release cut](/quest/m3/release/cut.md) - the cut lands before this milestone's work starts
