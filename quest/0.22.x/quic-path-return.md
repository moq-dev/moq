# [L] An outage's losses don't hold a trunk below its rate

## Goal

Once a link outage in either direction ends and a probe finds the path, the
congestion controller's response to the outage's losses doesn't hold an
MPEG-TS trunk below its multiplex's rate, so what it produces after the return
reaches the subscriber inside a 2 s `moq export ts --delay` behind a short
queue too. Graded on the relay matrix of
[moq-dev/moq#8559](https://github.com/moq-dev/moq/issues/8559) by
`just rs quic-sim`'s `tests::outage::measure`: a trunk catches up inside a
delay when everything produced from the link's return on reaches the
subscriber within it. Today it misses two of its 18 cells, both short-queued
(`cake`-like) at 2 s: relay→subscriber, and both ways. The consumer is
MPEG-TS trunks, which compete with SRT on outage loss.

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

Decided 2026-12-13 (maintainer,
[moq-dev/moq#11562](https://github.com/moq-dev/moq/pull/11562#issuecomment-7676607926)):
✅ land the Data-space PTO backoff cap (2^2, with a bare PING past it) and the
RTT fix in #11562, and rewrite this quest to what remains: an outage's losses
holding a trunk below its rate (rejected: fix the congestion response in
#11562 too; delete this quest and accept the short-queued 2 s misses).

Measured on [moq-dev/moq#11562](https://github.com/moq-dev/moq/pull/11562)
(`tests::outage::measure`, seeds 0–2: 20 Mb/s, 100 ms RTT, a 9.95 Mb/s
multiplex served newest group first, a 5 s outage, short-queued and
bufferbloated, both ends on moq-tokio's default transport: KBR, no MTU
discovery, 4 MiB windows). Every direction the outage took down carries a
datagram again 0.05–0.46 s after the return, and every bufferbloated cell and
every 5.75 s and 11.71 s cell passes. What misses 2 s short-queued is the rate
after the path is found (traced on seed 0 at 3534c12e1d under kuic's default
BBR3, while probes past the cap still carried data; KBR is BBR3 with an RTT
step-down, and these traces weren't repeated under it):

- **Relay→subscriber** (0.00–0.77 s of post-return video misses 2 s): the
  relay declares persistent congestion (RFC 9002 §7.6), and `kongest::bbr3`'s
  `on_loss` collapses the window to `min_pipe_cwnd`, 4 packets (5.8 KB at
  0.8 s). It regrows to 293 KB by 1.7 s, and the restart then loses packets in
  the 15 ms queue. Video produced 30 ms after the return arrived 2.13 s after
  it.
- **Both ways** (1.01–1.06 s misses 2 s): no collapse, but BBR's window holds
  at 42–45 KB, its bandwidth estimate drops from 2.50 to 1.75 MB/s, and it
  delivers about 3 Mb/s for 2.5 s, until its next bandwidth probe raises the
  window at 2.9 s.

The same transport with the backoff uncapped met 9 of 18 cells, the downed
directions carrying nothing for 1.93–2.43 s after the return.

The fix belongs in `kongest`'s loss response after a blackout (persistent
congestion's collapse, and BBR's short-term loss bounds `bw_shortterm` and
`inflight_shortterm`), not the probe timer. Grade it on the two missing cells
without losing any of the other 16, keep `tests::outage`'s gate tests green,
and check `just bench-cc`'s scorecard for the controller every connection
runs. A departure from an RFC 9002 or BBR draft requirement is the
maintainer's call.

Public API: none. Wire: none.

## Closes

- [#8559](https://github.com/moq-dev/moq/issues/8559) - a 5 s outage costs a trunk about the outage, whatever the delay

## Related

- [Buffered exports pick their group order by measurement](/quest/0.22.x/export-order.md) - the send-order half of the same outage
- [Per-stream and per-datagram deadlines](/quest/m4/quic-deadline.md) - faster recovery below a deadline
