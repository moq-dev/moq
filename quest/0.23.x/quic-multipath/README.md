# [S] QUIC multipath drivers and striping

## Goal

Wire `kuic`'s `0.23.0` public multipath API ([path-api](/quest/0.23/quic-multipath/path-api.md))
into `moq-tokio`, `moq-uring`, `moq-relay`, and `moq` binaries on Linux, then
enable multi-path striping across available links, and document bonded
contribution in `doc/`.

This epic's own work, once its children land: write the `doc/` guide to bonded
contribution explaining what both ends need, when a backup path carries traffic,
and how to read per-path stats.

## Plan

All breaking `kuic` and `kuic-sock` public API changes (`path::*`,
`Transmit::local`, and `kuic_sock::udp::Transmit::interface_index` with
`#[non_exhaustive]`) land in `0.23.0` under
[path-api](/quest/0.23/quic-multipath/path-api.md), keeping Linux driver wiring
and multi-path striping strictly semver-additive in `0.23.x`.

See [the 0.23 multipath epic](/quest/0.23/quic-multipath/README.md) for the
full history of settled multipath architecture, measurement, and failover
decisions.

## Related

- [kuic opens multipath to its users](/quest/0.23/quic-multipath/path-api.md) - `0.23.0` breaking `kuic` and `kuic-sock` API prerequisite
- [kuic's client migrates to a server's preferred address](/quest/0.24/quic-preferred-address.md) - where extra paths go when a relay advertises one
