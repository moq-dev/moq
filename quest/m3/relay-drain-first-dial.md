# [S] A draining relay closes a cluster link still on its first dial

## Goal

When a relay drains while a cluster link is still on its first dial, it closes
that dial instead of dropping it. A session that comes up in that window gets
a GOAWAY, and the neighbor moves its routes the way it would for any drained
link, instead of seeing an abrupt close.

## Plan

Found by [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979)'s review.
The neighbor link's drain in `rs/moq-relay/src/cluster.rs` (`None => drop(serving)`,
"A first dial still running has nothing to drain") drops a dial that hasn't
established yet. #9979 added `Connecting::close`, which decides under one lock
whether a session was published: it stops a dial still running and closes a
session that has just come up. That close sends no GOAWAY, though, so it alone
doesn't meet the Goal. Make the same atomic stop decision, and when it finds a
published session, drain that session through `serving.drain_link`, the
GOAWAY-aware path an established link already takes. Then add a sim test where
the session is published after drain begins but before that decision, and
assert that the neighbor receives a GOAWAY and moves its routes.

Decided 2026-11-30 (maintainer, /quest-plan): ✅ m3 (rejected: folding it into
reversible-drain, Drop), because it is a narrow rollout window, not a
0.22.0 cut blocker. Reversible drain was dropped on 2026-12-01
([embedder slots](/quest/m3/embedder-slots/README.md) records why), so this
quest stands alone.
