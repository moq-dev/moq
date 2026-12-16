# [M] Keep a growing network backlog out of TS source clock drift

## Goal

A PCR-paced TS source on a persistently slow path can lose late pictures
without the network backlog alone ending the export as a source clock error.
Still reject a genuinely out-of-tolerance source.

## Plan

[The export order comparison](https://github.com/moq-dev/moq/pull/11871)
reproduced this with oldest-first group delivery, a 9.95 Mb/s multiplex,
100 ms RTT and a 6 Mb/s FIFO of 96 packets at 5.75 s delay. At 8 Mb/s
and 128 packets it also failed at 11.71 s. Newest-first completed on both
slow paths, losing 19.48 s and 8.44 s respectively in the 36 s clip. Reproduce with a paused clock in the jitter tests,
distinguish accumulating network lag from source drift without loosening the
30 ppm bound, then remeasure TS and SRT egress order on both paths.
A continuously growing backlog differs from the ramp followed by a drain
in [the turnaround fix](https://github.com/moq-dev/moq/pull/11714).
