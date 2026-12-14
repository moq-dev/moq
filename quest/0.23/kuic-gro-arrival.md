# [S] kuic's ACK Delay counts from a GRO batch's arrival for every segment

## Goal

Every segment of a GRO batch measures its ACK Delay from the batch's kernel arrival, as the batch's first segment does, so event-loop lag stays out of the peer's RTT samples, while receive timestamps still report one arrival per batch.

## Plan

[moq-dev/moq#11565](https://github.com/moq-dev/moq/pull/11565) records each 1-RTT packet's `Received::arrival` for its ACK Delay (`Conn::on_packet_authenticated`). `moq-tokio` (`quic/driver/endpoint.rs`) and `moq-uring` (`quic/driver/endpoint.rs`) pass the batch's one stamp to its first segment only, since `Some` also asks kuic to report it as a receive timestamp, so every later segment falls back to `now`. A GRO batch's largest packet is its last segment, so most ACKs still fold the lag in.

`Received` has public fields and no `#[non_exhaustive]`, so telling the two uses apart changes its shape: an `arrival` that carries the instant and whether to report it as a receive timestamp, set on every segment by both drivers and every `Received` literal in kuic's tests and benches. Without the shape change, a connection could infer it, giving a datagram with no arrival handled at the same `now` as its last stamped one that arrival for its ACK Delay; that couples kuic to how both drivers split batches.

## Waiting

- Maintainer: How should a GRO batch's later segments get the batch's arrival for their ACK Delay?
  - Change `Received::arrival` to carry the instant and whether to report it, in 0.23 (Recommended) - explicit, and both drivers set it on every segment
  - Infer it in kuic from the previous stamped datagram at the same `now`, patch-safe in 0.22.x - no API change, but relies on how the drivers split batches
