# [M] Each received stream byte is copied once, not twice

## Goal

A stream byte the Tokio driver receives is copied out of a shared buffer once on
its way to a [`Lease`](/rs/kuic/src/connection/streams/lease.rs), not twice,
without letting a leased or retained byte pin more than its share of a receive
batch. A paired `swole bench` of `rs/kuic`'s `receive` target and a relay round
(`just bench-relay origin/main quic`) show the change, or the PR records why it
did not pay.

## Plan

Found while explaining the 256-stream receive regression
([moq-dev/moq#11495](https://github.com/moq-dev/moq/pull/11495)): since
[moq-dev/moq#10378](https://github.com/moq-dev/moq/pull/10378), `Leased::extend`
copies every byte it fills out of the assembler's slices, so a slice never pins
its whole receive batch. That copy alone costs 9 to 13% of
`receive_lease[read/streams_256/*]` (paired `swole bench`, copy removed against
kept). The driver already copied the same bytes once:
`rs/moq-tokio/src/quic/driver/endpoint.rs` moves each `recvmmsg` batch from its
scratch iovecs into `datagrams` before splitting it, because reading into
`datagrams` in place would mean reserving the worst-case iovec envelope while an
earlier batch is still shared. With the lease copying data out as it is read,
a batch stays shared only while an assembler holds out-of-order slices of it
(bounded by its defragmentation) or an application holds a received QUIC
datagram, so the driver's copy may now buy little.

Measure first: count how often the driver's `reserve` reallocates when reading
in place, and how long batches stay shared under `receive_loss`. Then read
in place if the reallocations stay rare, or keep the driver copy and record why.

## Waiting

- Maintainer: Is removing the Tokio driver's receive copy worth the change to its buffer handling?
  - Measure and remove it (Recommended) - every received byte pays two copies today, and the lease copy alone was 9 to 13% of the 256-stream receive benches
  - Drop the idea - the driver copy is cheap next to decryption, and its fixed scratch buffer keeps receive memory predictable

## Related

- [Relay receive backlog](/quest/0.22.x/relay-receive-backlog.md) - the relay's receive throughput under a join storm
