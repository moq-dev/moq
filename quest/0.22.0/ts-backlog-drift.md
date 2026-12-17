# [M] Remeasure TS and SRT egress order on narrow paths

## Goal

TS and SRT egress order compared oldest first against newest first on the slow
paths of [the export order comparison](https://github.com/moq-dev/moq/pull/11871),
now that an oldest-first backlog no longer ends the export as source clock drift
([#12261](https://github.com/moq-dev/moq/pull/12261)). The results decide
[#12300](https://github.com/moq-dev/moq/issues/12300).

## Plan

Measure TS **and** SRT egress, each oldest first and newest first, with the
9.95 Mb/s multiplex at a 5.75 s delay, 100 ms RTT, through a 6 Mb/s FIFO of 96
packets and an 8 Mb/s FIFO of 128 packets. Report, per cell, whether the export
completes, seconds of the 36 s clip's video lost, and skips. `test/ts/run.sh`
has `--rate` and `--queue` but no RTT setting (moq-shaper runs 25 ms each way),
no SRT egress, and no switch for the delivery order that `skipping()` in
`rs/moq-mux/src/container/ts/export.rs` sets, so add those first.

#12261 measured only TS at 50 ms RTT, through userspace moq-shaper with a
192 ms queue (about 96 and 128 packets), one run per cell
(`test/ts/run.sh --hrd --duration 36 --rate {6,8}000000 --queue 192ms --delay 5.75s`).
Seconds of the 36 s of source video missing from the capture:

| Order | 6 Mb/s | 8 Mb/s |
|---|---|---|
| newest first (main's TS/SRT order) | 18.8 s | 11.2 s |
| oldest first, before #12261 | 13.0 s | failed: `-171879.4 ppm off ours` |
| oldest first, with #12261 (head 1b0808a) | 13.0 s | 2.0 s |

The newest-first capture starts 6 s later (8.48 s against 2.48 s), since
newest first strands the joined group.

## Related

- [#12300](https://github.com/moq-dev/moq/issues/12300) - switches TS and SRT to oldest first once this and its other paths are measured
