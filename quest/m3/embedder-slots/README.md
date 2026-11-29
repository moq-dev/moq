# Embedder seams for externally steered blue/green relay slots

## Goal

An embedder of `moq-relay` can run blue/green relay instances behind an
external `SO_REUSEPORT` router or supervisor on either the tokio runtime or
`io_uring` workers without forcing `runtime.workers` or `handoff.supervise`:
listeners accept externally bound sockets (QUIC, cluster QUIC, web HTTPS/HTTP,
TCP, Unix, and internal HTTP), single-socket and multi-worker listeners
(including `--cluster-listen`) accept a clean, composable `CidGenerator` trait
re-exported from `moq-quic` across `moq-tokio`, `moq-uring`, and `moq-relay`,
and `moq_net::server::Admission` plus `moq_relay::shutdown::Trigger` support
reversible `pause(timeout)` / `resume()` draining (exempting a dedicated
internal peer listener) distinct from terminal shutdown.

Non-goals: delaying or breaking the `0.22.0` release cut, shipping an external
`SO_REUSEPORT` router binary in this repository yet, or replacing standalone
`moq-relay`'s `handoff.socket` mechanism.

This epic has no work of its own beyond its children.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`):

- ✅ Scope this epic to the embedder seams in `m3` (rejected: also planning a
  deferred `m4`/`m5` quest for an upstream `SO_REUSEPORT` router binary now;
  drop). Placed in `m3` per [the questline rules](/quest/README.md) so it does
  not block the `0.22.0` cut and sorts by kind (additive vs API break) after
  the cut.
- ✅ Improve `moq_quic::ConnectionIdGenerator` directly (`CidGenerator` trait
  with `&self`, `validate -> bool`, deleting the factory-closure alias and
  empty `InvalidCid`, while keeping `RandomConnectionIdGenerator::set_shard` as
  the single shard encoder) and re-export it across `moq-tokio`, `moq-uring`,
  and `moq-relay` for both tokio and `io_uring` workers (rejected: a separate
  wrapper trait in `moq-tokio`; a narrow shard-config plus callback hook only;
  keeping the clunky `&mut self` factory closure unchanged).
- ✅ Make `moq_net::server::Admission` and `moq_relay::shutdown::Trigger`
  themselves reversible with `pause()` / `resume()` under one lock (rejected:
  adding a separate `Relay`-only standby handle beside `shutdown::Trigger`).
- ✅ Externally bound sockets are mutually exclusive with `handoff.socket`:
  fail loud at `Relay` load if both are configured (rejected: allowing
  mixed-mode handoff and externally bound sockets).

## Related

- [Keep cluster routes for sessions that stay on a draining relay](/quest/m4/relay-handoff-routes.md) - cross-generation internal peer link during overlap
- [Keep WebRTC flows across a relay handoff](/quest/m5/relay-handoff-webrtc.md) - shared-port non-QUIC UDP forwarding across generations
- [A relay exits promptly once its drain deadline force-closes sessions](/quest/m3/drain-exit.md) - terminal drain teardown
- [A relay dials from its listening socket](/quest/m3/relay-one-socket.md) - socket sharing on the tokio runtime
