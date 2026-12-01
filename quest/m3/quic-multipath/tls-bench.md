# [S] kuic benches a handshake and 1-RTT packets on real TLS

## Goal

kuic's `endpoint` bench gains `endpoint_tls/handshake` and
`endpoint_tls/one_rtt`, which run on the rustls provider rather than
`fuzz::Plaintext`, so a change to packet protection or the TLS provider is
counted against its merge-base on real crypto. Bench code only; nothing a
connection runs changes.

## Plan

Split out of [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)
(see [the epic](/quest/m3/quic-multipath/README.md)). Lift commit
`a7ff14e39d` from its branch: `Setup::tls`, its wiring in `Pair::new`, and
`mod tls` in `rs/kuic/benches/common/mod.rs`, and `bench_tls` with its
`stream` helper in `rs/kuic/benches/endpoint.rs`. Drop the
`server_paths`/`client_paths` lines and the `MOQ_QUIC_BENCH_PATHS` comment,
which belong to the protocol.

Register both rows with the instruction counter so
`sh/rs/instructions.sh compare` counts them; the next two pieces are gated
on them.

## Related

- [Per-path keys in moq-crypto](/quest/m3/quic-multipath/path-nonce.md) - measured on these rows
