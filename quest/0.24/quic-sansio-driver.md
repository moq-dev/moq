# [L] A runtime-free QUIC driver

## Goal

A caller with its own event loop and UDP socket runs moq sessions over kuic, with no
runtime in the library. The driver owns kuic's endpoint, its connections, and TLS. The
caller hands it each datagram it receives, sends each one the driver returns, and polls it
on each wake and at the deadline the poll returns. Its connections implement moq-net's
`transport::poll::Session`, so moq-net's `Client::connect` and `Server::accept` take them.
No tokio or io_uring is in its dependency tree.

The first consumer is [kixel-ai/rust2](https://github.com/kixel-ai/rust2)'s exporter,
whose C, C++, and Kotlin bindings drive it from their own loops
([sessions on sans-IO QUIC](https://github.com/kixel-ai/rust2/blob/main/quest/m3/session-quic.md),
which rust2 keeps in its deferred milestone).

## Plan

Moved to m4 2026-11-12 (maintainer, /quest-audit): its only consumer is deferred in rust2.

Decided with the maintainer on 2026-10-28, from
[kixel-ai/rust2#215](https://github.com/kixel-ai/rust2/pull/215):

- **The waits and driver poll forms have landed.**
  Once kuic owns its waits, a driver is I/O, timers, and a lock. This one is the
  timers and the lock, with the caller doing the I/O. Built earlier, it would carry the
  waiter tables that waits deletes.
- **Pull, like moq-net's `Driver`s.** The caller passes in each received datagram with its
  source address. It polls with its `kio::Waiter` on each wake, after each datagram, and
  at the deadline the poll returns, then drains outgoing datagrams, each with its
  destination, until none is left. The driver makes no calls back into the caller, and
  hands out owned bytes, since a binding can't lend a mutable buffer across a C ABI. A
  transmit into a caller's buffer, such as a GSO batch, can follow on
  [slab-pooled zero-copy kuic](/quest/0.24/relay-fast-path/quic-engine.md).

Open, for whoever starts it:

- Where it lives: a module in kuic, which doesn't depend on moq-net today, or a crate
  of its own.
- Whether it ships with WebTransport over HTTP/3, sharing
  the drivers' `quic::web` API (moq-tokio's is public only under
  `test-support` since [moq-dev/moq#8957](https://github.com/moq-dev/moq/pull/8957)), or with raw
  QUIC's moq ALPN first.
- How it builds its TLS configs (identity, roots, fingerprint pinning) without
  moq-tokio's `tls` module.

Decided 2026-11-07 (maintainer, /quest-plan from the API shape audit):
this driver is the one shared core, not a third copy. moq-tokio's
`quic::driver` and moq-uring's `quic` become I/O loops around it, so the
endpoint, connection table, and timer logic exist once. Not chosen: a third
driver that mirrors the other two. Mirror the two drivers' names and
signatures where they still differ. Test it against
moq-tokio's server over loopback on simulated time. Bound a hostile peer's cost as the
other drivers do.

Public API: a new driver, its endpoint and connection types, and their `poll::Session`
impl.
