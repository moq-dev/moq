# [S] moq reports each SRT connection's link health

## Goal

An operator running `moq`'s SRT import or export can tell a fault on the
SRT leg from one further up the contribution chain, using the log alone.
Each connection logs a periodic line with:

- smoothed RTT;
- packets lost and retransmitted;
- too-late drops, the one counter that means the output has a hole;
- buffer time against the configured latency.

On an export, SRT's sender-side loss also lands in the connection's `Wire`
lost bytes, which QUIC uses the same way. No SRT-specific public handle.

## Plan

The fork is kodecs's `kodecs-srt` (decided 2026-11-30), so the statistics land in
`kodecs-srt` first and reach `moq-srt` through a version bump.

Decided 2026-11-28 (maintainer, `/quest-import` of
[moq-dev/moq#9776](https://github.com/moq-dev/moq/issues/9776)):

- ✅ Build on the [SRT fork](/quest/m3/srt-fork.md) and fill the figures
  srt-protocol 0.4.4 leaves at 0, where they are computed (rejected: deriving
  them in the srt-demux driver from ACK and NAK packets, and waiting for
  srt-demux before reporting anything). In 0.4.4, nothing writes
  `rx_loss_data`, `rx_loss_bytes`, `tx_retransmit_bytes`,
  `tx_average_rtt`, or `rx_average_rtt`. RTT is computed in the receiver's
  ARQ and read from ACKs on the sender, then dropped.
- ✅ No SRT-specific public handle, and no `set_lost_bytes` from receive
  loss. The issue suggested `wire.set_lost_bytes(rx_loss_bytes)`, but
  `Wire`'s lost bytes are sent bytes declared lost, part of `sent_bytes`.
  Receive-side loss would skew `wire_lost / wire_tx` (`doc/concept/stats.md`).
  So only an export's sender-side loss goes there.
- RTT and loss reach the hang stats track through `srt --report`, which
  [moq-dev/moq#10436](https://github.com/moq-dev/moq/pull/10436) added. This quest gives it real
  numbers to carry.
- m3: a named contribution user is waiting on it.

Guidance:

- `moq-srt` already reads the statistics every 250 ms
  (`STATISTICS_INTERVAL`). Log per connection at `info` every few seconds,
  with deltas since the last line, so many connections don't flood the log.
  Make the line's fields structured `tracing` fields.
- Test on loopback with `moq-shaper` in front of SRT, impairing with
  bufferbloat (a rate cap that queues until it drops) per AGENTS.md rather
  than netem random loss. A paced sender under the cap never fills the
  queue, so send controlled bursts that overflow the shaper's queue budget,
  and assert that the shaper actually dropped packets. First case: a long
  latency, so retransmits climb and too-late drops stay 0. Second case: a
  short latency with the cap well below the bitrate, so too-late drops climb.
  Assert direction only, and mock time where the fork's driver allows it.

## Required

- [SRT fork](/quest/m3/srt-fork.md) - the owned stack whose statistics this fills

## Closes

- [#9776](https://github.com/moq-dev/moq/issues/9776) - report each SRT connection's link health
