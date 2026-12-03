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
