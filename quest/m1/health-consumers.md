# [M] Browser reporters feed client health

## Goal

The client health grade from
[moq-dev/moq#6654](https://github.com/moq-dev/moq/pull/6654) grades a browser
publisher's loss and headroom, and its limits are re-measured against the
numbers the browser reporters publish.

## Plan

Done in the quest's PR: `transport.sentBytes` (the connection's cumulative
bytes sent) in the `stats` and `echo` snapshots, loss and headroom graded over
it so they hold for a connection carrying several broadcasts, `moq export
health` as the first consumer, and `moq import --report` reporting it. `moq-dev/studio` m0 (`quest/m0/pin-moq-tip.md`) and
`moq-dev/hang.live` m2 (`quest/m2/network-xray.md`, reading `Hang.Health`) read
the grade in their own repositories once they move to a `main` with it, and
[Preflight](/quest/m3/stats/preflight.md) will too.

The browser `stats` and `echo` reporters now publish uptime, PROBE RTT, and
the send rate, sent bytes, lost bytes, lost packets, and sample age available
from a shared WebTransport sample. Chrome 157 exposes no `getStats()` by
default. Enabling its experimental `WebTransportStats` exposes a send rate
and RTT, but the dictionary still lacks sent bytes and stream loss counters.

With a browser publisher offering 9.2 Mb/s through `moq-shaper`, 12 consecutive
one-second reports per profile gave median PROBE RTTs of 2 ms on loopback,
85 ms at 12 Mb/s, and 142 ms at 8 Mb/s. The shaped paths added 40 ms each
way and allowed 100 ms of queuing. Delivered payload was 9.20, 9.20, and
7.90 Mb/s respectively. RTT alone graded healthy even as delivery fell behind.
Neither loss nor headroom had the counters needed to grade it.

With `<moq-publish stats>` and `<moq-watch echo>` running 30 fps video
targeting 1.5 Mb/s, a 1 Mb/s publisher uplink overflowed its finite queue
191 times. In two consecutive five-second windows the publisher skipped
1/152 and 3/151 frames and the viewer reported 23/133 and 4/135 frames late.
Loopback had no skips or late frames in the same windows. No decode errors
or stalled time were reported. These runs exercise the 1% and 5% share
boundaries but give no basis to change them.

- Re-measure the thresholds in `rs/hang/src/health.rs` against what the browser
  reporters then publish, with `moq-shaper` impairing the link by bufferbloat
  (a finite queue), not random loss, in a browser driven by `agent-browser`.
  The recorded limits divided by media bytes on native QUIC; native `sentBytes`
  adds overhead and retransmissions, which nudges headroom toward worse and
  loss toward better.
- The demo dashboard (`demo/web`) does not show the grade yet.

## Waiting

- Chromium: calibrating publisher loss and headroom requires a browser exposing
  `bytesSent`, `bytesLost`, and `estimatedSendRate` from a live WebTransport
  session. Check the dictionary before running the finite-queue sweep.
