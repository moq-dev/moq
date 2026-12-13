# [M] Expire kuic admission grants by liveness, not credit-event count

## Goal

A kuic writer woken with a grant of connection credit keeps it until it polls, even when the driver
handles several ACKs or `MAX_DATA` frames before the writer's task runs, and a grant whose writer gave
up never strands credit, even on a connection with nothing in flight to produce another credit event.

Found by [moq-dev/moq#11411](https://github.com/moq-dev/moq/pull/11411): an unpolled grant lapses
after two credit events (an ACK frame, a `MAX_DATA`, a send window change, or a qmux record). A batched
driver can revoke a live writer's grant, and a `MAX_DATA`-exhausted connection with nothing in flight
never revokes a dead writer's.

## Plan

- Measure first: count how often a grant lapses before its writer polls under moq-tokio's driver
  (`IO_LOOP_BOUND` datagrams per pass) and qmux's flush loop, with a relay workload saturating
  `MAX_DATA`.
- Expire grants from `now`, checked where credit is settled, so expiry no longer depends on wire
  framing, and add a wake on the connection's existing timer so an idle connection still reclaims
  a dead writer's grant.

## Waiting

- Maintainer: how should a grant expire?
  - A deadline from `now` (Recommended) - decouples expiry from framing and bounds idle stalls; needs a deadline value and a timer check where credit settles
  - Per driver turn (end of datagram batch or qmux flush) - smaller change, still framing-coupled, and leaves the idle case open
  - Keep the event count - already shipped in [moq-dev/moq#11411](https://github.com/moq-dev/moq/pull/11411); accepts both edge cases
