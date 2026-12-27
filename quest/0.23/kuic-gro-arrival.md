# [S] kuic's ACK Delay counts from a GRO batch's arrival for every segment

## Goal

Every segment of a GRO batch measures its ACK Delay from the batch's kernel arrival, as the batch's first segment does, so event-loop lag stays out of the peer's RTT samples, while receive timestamps still report one arrival per batch.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of `Maintainer:` waits): ✅ change `Received::arrival` in `0.23` to carry both the arrival instant and whether to report it as a receive timestamp, with both `moq-tokio` and `moq-uring` setting it on every GRO segment (rejected: inferring the batch arrival in kuic from the previous stamped datagram at the same `now` in `0.22.x`, which couples kuic to how drivers split GRO batches).

[moq-dev/moq#11565](https://github.com/moq-dev/moq/pull/11565) records each 1-RTT packet's `Received::arrival` for its ACK Delay (`Conn::on_packet_authenticated`). `moq-tokio` (`quic/driver/endpoint.rs`) and `moq-uring` (`quic/driver/endpoint.rs`) currently pass the batch's one stamp to its first segment only, since `Some` also asks kuic to report it as a receive timestamp, so every later segment falls back to `now`. A GRO batch's largest packet is its last segment, so most ACKs still fold event-loop lag into ACK Delay.

Steps:
- Replace `Received::arrival: Option<Instant>` in `rs/kuic/src/endpoint.rs` with a type carrying both the kernel arrival `Instant` and whether to report it as a QUIC receive timestamp (keeping `None` for a caller that knows no arrival).
- Update `Conn::on_packet_authenticated` (and its callers in `kuic`) to measure ACK Delay from the arrival `Instant` on every stamped segment, while reporting a receive timestamp only when the arrival marks it reportable.
- Update both drivers (`moq-tokio` and `moq-uring`'s `quic/driver/endpoint.rs`) to stamp every segment of a GRO batch with the batch's arrival instant, marking only the first segment reportable as a receive timestamp. Without a kernel timestamp (always on Windows), keep both drivers' fallback to the receive's own instant, still reportable on the first segment.
- Update every `Received` literal in `kuic`'s tests and benches, add a regression test verifying that later segments in a GRO batch measure ACK Delay from the batch arrival without emitting duplicate receive timestamps, and mark the PR title `!` with migration guidance in `## Impact` for `MIGRATE.md`.

Public API: breaking change to `kuic::Received::arrival`. Wire: none.
