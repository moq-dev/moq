# [S] moq-tokio's QUIC driver counts oversized data sends

## Goal

An operator running the tokio QUIC backend can see how many data datagrams the
route refused with `EMSGSIZE` (MTU probes excluded), as moq-uring already
reports through `metrics::Snapshot::tx_oversized` and the relay's
`moq_relay_uring_tx_oversized_total`. Today moq-tokio only logs them, through a
warning rate-limited to once a minute and shared with every other send error,
so other send errors in the same minute can hide a burst of them.

## Plan

From [moq-dev/moq#11559](https://github.com/moq-dev/moq/pull/11559), which
classifies probes in both drivers (`Payload` in
`rs/moq-tokio/src/quic/driver/runtime/mod.rs`) but counts only in moq-uring,
because moq-tokio's driver has no metrics surface of its own.

- Count in `send_failed` before the log throttle, for every non-probe
  `EMSGSIZE`, counting each GSO segment.
- Expose the count where the maintainer picks below, and have moq-relay export
  it next to its uring series.

## Waiting

- Maintainer: Where should moq-tokio expose its count of oversized data sends? Today it has no driver metrics; the per-connection counters are moq-net's public `transport::Wire`, which has a JS counterpart.
  - Endpoint-level counter on moq-tokio (Recommended) - a socket-wide count like moq-uring's, read from the endpoint or server handle; adds moq-tokio public API only
  - Per-connection field on moq-net `transport::Wire` - visible in session stats, but a moq-net and JS API change for a socket-level event
  - Log only - keep today's rate-limited warning and add no API
