# [S] Bound kuic unacknowledged packet-number distance so PacketNumber::new cannot panic

## Goal

`kuic` never panics on large unacknowledged packet-number distances: `PacketNumber::new` returns `Option<PacketNumber>` and connections close with `PROTOCOL_VIOLATION` before the 4-byte encoding limit (e.g. `2^30`), verified by a lowered-bound regression test and `just bench-kuic count`.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12309](https://github.com/moq-dev/moq/issues/12309) (found by `clippy::panic` during `quest/0.22.x/panic-lints-spike.md`; inherited from `quinn-proto`).

Today `PacketNumber::new` (`rs/kuic/src/packet.rs`) panics with `"packet number too large to encode"` once `next_packet_number - largest_acked` reaches `2^31`. A peer that never ACKs our 1-RTT packets while continuing to send ack-eliciting packets resets the idle timer and drives ACK-only sends through `rs/kuic/src/connection/mod.rs:2991,6190` and `rs/kuic/src/connection/packet_builder.rs:98` until it panics remotely.

Approach:
- Change `PacketNumber::new` (`rs/kuic/src/packet.rs`) to return `Option<PacketNumber>` so packet-number encoding cannot panic.
- Enforce a bound well below `2^31` (e.g. `2^30`) on unacknowledged packet-number distance in `rs/kuic/src/connection/`, closing the connection with `PROTOCOL_VIOLATION` instead of encoding past the limit.
- Add a regression test with a lowered bound driving a peer that never ACKs while sending ack-eliciting packets, asserting clean `PROTOCOL_VIOLATION` closure instead of a panic.
- Record the carried fork change in `rs/kuic/README.md` (per `CONTRIBUTING.md`) and measure `just bench-kuic count` since this sits on the per-packet send path.

Public API: none. Wire: none.

## Hosts

- linux - runs `just bench-kuic count`
- x86_64 - `just bench-kuic count` compares against x86_64 baselines

## Closes

- [#12309](https://github.com/moq-dev/moq/issues/12309)

## Related

- [Gate clippy::panic on the six untrusted-input crates](/quest/0.22.x/gate-clippy-panic-untrusted-crates.md) - enforces `clippy::panic` on `kuic`, which flagged this site
