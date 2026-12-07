# [S] Unstall a read draining an ended track via local copy recovery

## Goal

When a track has already ended cleanly (`Front` no longer holds a standby) and a reader still draining a short group stalls on its serving copy, `Recover` switches the read onto another copy at the same relay that already holds frames past the reader's position, resolving the `FailoverChain.tla` open-finding config without hanging.

Non-goals: keeping metadata standbys alive for ended tracks or changing wire formats.

## Plan

Follow-up of [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314) (`route-health/failover`), tracked in [moq-dev/moq#10339](https://github.com/moq-dev/moq/issues/10339).

Decided 2026-12-02 (maintainer, `/quest-import`): ✅ let local `Recover` (`rs/moq-net/src/model/resume.rs`) move a stalled short group onto another copy at the same relay that already holds more frames once its source falls behind for the reader's budget (rejected: keeping a metadata standby route armed in `Front` while any reader drains an ended track).

Steps:
- Update `Recover::poll` in `rs/moq-net/src/model/resume.rs` so `Cause::Stalled` consults `self.held(index)` (other copies holding frames past the reader's progress) once the stalled source lags past the reader's budget, rather than parking in `Poll::Pending` when `generation == self.generation`.
- Mirror in `rs/moq-net/verify/failover/FailoverChain.tla`, verify the open-finding config passes, and drop its `\* Open finding:` line (run `/verify-failover` and `/verify-resume`).
- Add a paused-clock Rust unit/integration test reproducing the ended-track drain stall and recovery.

Public API: none. Wire: none.

## Closes

- [#10339](https://github.com/moq-dev/moq/issues/10339)

## Related

- [A stalled route yields to its standby](/quest/m3/route-health/failover.md) - sibling route-health failover work (Rust standby failover and `EndedRead.cfg` already landed in [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314))
