# [M] Per-datagram send deadlines in kuic and moq-net

## Goal

A queued QUIC datagram can carry a send deadline so a datagram that cannot reach
the peer before its subscriber's `max_delay` is dropped from the send buffer
instead of transmitted seconds late behind congestion, keeping congested
datagram delivery p99 within budget without adding per-stream deadline overhead
or growing single-path connection size.

Non-goals: per-stream send deadlines and proactive tail-loss probes (reverted
from `#13507` after measurements showed 0.1–2.5% `kuic` instruction overhead
and +96 B/connection for ~0.1% stream change and unchanged p99 on `moq-net`
groups; revisit stream deadlines only with a new zero-overhead design).

## Plan

Decided 2026-12-24 (maintainer, `#13507` revert) and rescoped 2026-12-28
(maintainer, `0.23` audit & roadmap plan): ✅ rescope from `#13507` (commit
`4a3cfa2203`) strictly to **per-datagram send deadlines** (`DatagramTerms`,
`DatagramSend::deadline`, `send_datagram_by`), dropping per-stream deadlines
and proactive tail-loss probes so `kuic` pays zero per-stream hot-path or
per-connection struct regression, and target `0.23.x` alongside
[datagram-max-delay](/quest/0.23.x/datagram-max-delay.md).

Why datagrams specifically (`moq-dev/moq#7517`): behind a 2 Mbit/s bottleneck
fed 4 Mbit/s, ~25% of datagrams were lost and survivors' p99 reached ~8.2 s
(p50 ~50 ms) because the sender's 1 MiB QUIC datagram buffer absorbed overload
and never expired stale datagrams by age.

Steps:

- **`kuic`**: carry an optional send deadline on queued datagrams (`send_datagram_by`),
  dropping any queued datagram whose deadline has passed (accounting for
  estimated forward one-way delay `min_rtt / 2`, counted in connection stats)
  before building a packet with it. A datagram without a deadline behaves
  identically to today, and non-datagram connections pay zero instruction or
  layout overhead (verified via `just bench-kuic count` and `one_path_layout`).
- **`kixel-net` / `moq-net` / `moq-tokio` / `moq-uring`**: expose an additive
  defaulted `send_datagram_by` method on `transport::poll::Session` (falling
  back to plain send on backends without deadline support), implemented by
  `moq-tokio` and `moq-uring` over `kuic`.
- **`moq-net` publisher**: restore `DatagramTerms` and `DatagramSend::deadline`
  so `moq-lite-05/06` subscriptions with `max_delay` (and `moq-lite-08-wip`
  once [datagram-max-delay](/quest/0.23.x/datagram-max-delay.md) lands) feed
  the datagram deadline while keeping newest-first ordering within a
  subscription.
- **Verification**: re-run `#7517`'s `datagram_delivery` bufferbloat benchmark
  (reporting offered, delivered, expired counts, and p50/p95/p99), verifying
  p99 stays within `max_delay` behind the bottleneck, loopback delivery is
  unchanged, and `just bench-kuic count` shows zero regression on stream rows.

Public API: additive `send_datagram_by` and datagram-expired stats counter in
`kuic`, `kixel-net`, `moq-tokio`, and `moq-uring`. Wire: none.

## Related

- [Datagram Max Delay](/quest/0.23.x/datagram-max-delay.md) - feeds the datagram deadline from `moq-lite-08-wip`'s `DATAGRAMS`
