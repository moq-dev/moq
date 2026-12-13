# [S] kuic abandons a path only once the peer validated the one taking over

## Goal

A kuic end never abandons the path it leaves before the peer has validated
the path the data moves to, so an honest connection on a lossy link never
closes with `NO_VIABLE_PATH` because the two ends abandoned and validated in
different orders.

## Plan

Carried from the deleted `failover-and-api.md` (the round-4 outside review of
[the path lifecycle](https://github.com/moq-dev/moq/pull/11240),
claude-fable-5-2, in under 0.1% of lossy honest runs), found unhandled by the
round-2 review of [failover](https://github.com/moq-dev/moq/pull/11395).

Path 0 idles out at the client, then path 1 validates at the client:
`on_path_up` (`rs/kuic/src/connection/multipath.rs`) runs `abandon_expired`,
which sends PATH_ABANDON(0), because `on_path_idle` checks only this end's
Live state. The server abandons path 0 while its own PATH_CHALLENGE on path 1
is still unanswered; if that challenge is lost, `path_validation_failed`
finds it the last open path and closes with `NO_VIABLE_PATH`.

Put one check on the path taking over in `on_path_idle`, which both the idle
timer and `abandon_expired` reach, and in `abandon_path`, which checks only
this end's `last_live` today: it requires evidence the peer completed
validation. An ACK of a later packet is not enough, since a lost
PATH_RESPONSE leaves the peer validating while this end's other packets are
acknowledged; the peer's own traffic on the path after its PATH_CHALLENGE
went unanswered, or an ACK of the PATH_RESPONSE's packet, is. The `kuic-failover` fuzz mode hides the case today:
`rs/kuic/src/fuzz/connection/failover.rs`'s `carried_without` abandons only when the server's state is
Live, which a real application calling `abandon_path` cannot see; make it
abandon from the client's view alone, and add a regression input for what
that finds.

## Related

- [Failover](https://github.com/moq-dev/moq/pull/11395)
