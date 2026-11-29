# [L] A moq-quic connection on one path costs what it did before multipath

## Goal

With multipath off, or negotiated and on one path, a moq-quic connection
spends no more CPU per packet or per handshake than before multipath: the
instructions per iteration of `benches/receive` and `benches/streams`, and a
handshake's, match those of `e88299b48` (the commit before multipath) within
1%, and their timings within the benchmarks' noise.

## Plan

Where it stands after multipath landed, as Callgrind instructions per
iteration of both ends, which track the benchmarks' thread CPU time since
both builds retire the same instructions per cycle:

- `receive_lease/read/streams_1/packets_2`: 14,411 before, 14,803 after
  (+2.7%).
- `receive_lease/read/streams_16/packets_16`: 46,560 before, 48,235 after
  (+3.6%).
- A connected pair's setup, timed: 18.7 µs before, 19.6 µs after (+4%).

Where it goes: about a third is looking a path up by its ID, some 40 times per
datagram across both ends at five instructions each; about a quarter is moving
the larger datagram event, which now names its path and local address; the
rest is per-path bookkeeping (each path's keep-alive and idle timers, walking
the paths when observing waits, per-path stats). Setup grew because
`Connection` grew from 7,744 to 8,496 bytes and moves its path more often,
and the endpoint's connection record keeps per-path maps that allocate.

Recommended:

- Resolve the path once per datagram and once per transmit, and pass it
  borrowed through the receive and send call trees, split from the
  connection's other state, so no per-packet function looks a path up by ID.
- Keep path 0's entries in the endpoint's connection record (its connection
  ID count and reset token) inline, and allocate the per-path maps only once
  a second path opens.
- Commit a handshake benchmark, so setup cost has a baseline to regress
  against.
- Verify with Callgrind instruction counts per iteration against
  `e88299b48`, as above, since wall-clock runs on a shared host vary by more
  than the gap.

## Related

- [paths on Linux](/quest/m3/quic-multipath/paths-linux.md) - edits the same
  driver path; either order works
