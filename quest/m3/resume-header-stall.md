# [M] Recover route switches after header-only payload stalls without handing out expired groups

## Goal

A route switch away from a copy that delivered only group headers (0 frames) recovers cleanly on the new route instead of stalling forever, and never hands out a held header-only group past the reader's `max_age`.

Non-goals: changing `moq-lite` wire formats or public `moq-net` APIs.

## Plan

Found while building [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314), tracked in [moq-dev/moq#10338](https://github.com/moq-dev/moq/issues/10338).

Today `insert_group` -> `advance` (`rs/moq-net/src/model/track.rs`) advances `latest_group`, `newest_produced`, `max_key`, and `arrival` when a group header arrives with 0 frames, so `Consumer::latest_key()` and `Reader::boundary()` (`rs/moq-net/src/model/resume.rs`) raise the switch boundary to the empty stalled group while `held_at` sees 0 frames (`stop`/`resume` remain `None`). That both blocks recovery and bypasses `Old` expiry on the held header-only group.

Steps:
- Separate content-bearing (`revealed`) group progress from header-only arrivals in `boundary()` / `latest_key()`, or explicitly recover 0-frame groups from frame 0 while enforcing `Old` expiry on held header-only groups.
- Verify `js/net/src/resume.ts` and `js/net/src/track.ts` for the same header-only stall bug and fix both sides if JS shares it.
- Run `/verify-resume` and `/verify-failover`, and add paused-clock tests covering both `Stall::Headers` failover recovery and max-age expiry on held header-only groups.

Public API: none. Wire: none.

## Related

- [A stalled route yields to its standby](/quest/m3/route-health/failover.md) - route-health failover integration tests (`Stall::Headers`)
- [Consolidate moq-net track and resume state machines](/quest/m3/resume-track-consolidation.md) - broader resume consolidation

## Closes

- [#10338](https://github.com/moq-dev/moq/issues/10338)
