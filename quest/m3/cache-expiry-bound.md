# [S] The cache's idle expiry has a pinned, documented bound

## Goal

How long past `cache::Config::with_expiry` an idle group can stay cached is
pinned by a controlled-clock test, and either expiry is tightened so groups
leave close to the configured window or the bound is stated where the window
is configured (`with_expiry`, and the relay's cache option and docs).

## Plan

From [#10154](https://github.com/moq-dev/moq/issues/10154), a loose end of
[moq-dev/moq#10096](https://github.com/moq-dev/moq/pull/10096): with an
unbounded pool and a 30 s expiry, measured groups stayed cached 45 to 60 s.
`Pool::sweep` (`rs/moq-net/src/model/cache.rs`) runs every half window
(`sweep_interval`), dates a read or write only on the next pass, and expires a
group only on a pass after it was idle strictly longer than the window. That
reasoning puts the bound between 1.5x and 2x the window; the module doc calls
expiry approximate without a number.

- First pin the actual bound with a test on a mocked clock, stepping passes
  around a group's last touch, including a touch just after a pass.
- Then choose: tighten (sweep more often, or expire at the window rather than
  past it) only if reads and writes still never read a clock and the sweep's
  cost stays small; otherwise state the bound. Keep the rule that delayed
  cleanup only extends retention.
