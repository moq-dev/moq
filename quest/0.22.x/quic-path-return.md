# [M] A trunk catches up inside its delay after an outage

## Goal

After a link outage in either direction, an MPEG-TS trunk catches up inside
its `moq export ts --delay`, graded on the relay matrix of
[moq-dev/moq#8559](https://github.com/moq-dev/moq/issues/8559) (`--delay`
2 s, 5.75 s, and 11.71 s), and the outage doesn't leave smoothed RTT inflated.
Today a 5 s outage leaves the relay unheard for about 2 s after the link
returns, on its backed-off probe timer, so what it produces after the return
misses a 2 s delay. A two-way outage raises smoothed RTT from 105 ms to between
0.74 and 0.99 s. The consumer is MPEG-TS trunks, which compete with SRT on
outage loss.

## Plan

Decided 2026-11-12 (maintainer, `/quest-import` of
[moq-dev/moq#8559](https://github.com/moq-dev/moq/issues/8559)):
✅ plan this recovery quest in m3 and restore
[Per-stream and per-datagram deadlines](/quest/m4/quic-deadline.md) in m4
(rejected: recovery only; nothing on QUIC until the order fix is measured).
`quic-careful-resume` stays deleted until a redial's ramp is measured; the
issue reasons it but has not isolated it. (Superseded 2026-12-08, maintainer,
`/quest-plan`: re-opened in `/quest/0.24/quic-careful-resume.md` with a
measure-first redial-ramp precondition.)

Decided 2026-12-13 (maintainer,
[moq-dev/moq#11562](https://github.com/moq-dev/moq/pull/11562#issuecomment-7675718043)):
✅ restate the Goal as "after an outage, a trunk catches up inside its
`moq export ts --delay`", graded on the issue's relay matrix, and pick the
least aggressive Data-space PTO backoff cap that meets it (likely 2^2), plus
the RTT fix (rejected: cap at 2^1 to meet the old "within about one RTT"
wording, which the import agent wrote rather than the maintainer; cap at 2^2
without regrading; RTT fix only).

[moq-dev/moq#11562](https://github.com/moq-dev/moq/pull/11562) carries the
RTT fix, a Data-space backoff cap, and `rs/kuic/src/tests/outage.rs`, which
grades the matrix in simulation: a trunk catches up inside a delay when
everything produced from the return on reaches the subscriber within it. No
cap meets every cell. Short-queued, the 2 s cell fails one-way toward the
subscriber and both ways at every cap, because the congestion controller's
response to the outage's losses holds the rate under the multiplex's for 1 to
2.5 s after the path is found. The PR's `## Waiting` holds that decision and
the cap's cost on a peer that keeps talking without acknowledging.

Public API: none. Wire: none.

## Closes

- [#8559](https://github.com/moq-dev/moq/issues/8559) - a 5 s outage costs a trunk about the outage, whatever the delay

## Related

- [Buffered exports pick their group order by measurement](/quest/0.22.x/export-order.md) - the send-order half of the same outage
- [Per-stream and per-datagram deadlines](/quest/m4/quic-deadline.md) - faster recovery below a deadline
