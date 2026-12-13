# Embedder seams for externally steered blue/green relay slots

## Goal

An embedder of `moq-relay` can run blue/green relay instances behind an
external `SO_REUSEPORT` router or supervisor on either the tokio runtime or
`io_uring` workers without forcing `runtime.workers` or `handoff.supervise`:
listeners accept externally bound sockets (QUIC, cluster QUIC, web HTTPS/HTTP,
TCP, Unix, and internal HTTP) through the relay's existing per-`Role` socket
source, and single-socket and multi-worker listeners (including
`--cluster-listen`) accept a clean, composable `CidGenerator` trait re-exported from `kuic`
across `moq-tokio`, `moq-uring`, and `moq-relay`.

Non-goals: delaying or breaking the `0.22.0` release cut, shipping an external
`SO_REUSEPORT` router binary in this repository yet, replacing standalone
`moq-relay`'s `handoff.socket` mechanism, or a reversible pause: draining a
slot stays terminal.

This epic has no work of its own beyond its children.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`):

- ✅ Scope this epic to the embedder seams in `m3` (rejected: also planning a
  deferred `m4`/`m5` quest for an upstream `SO_REUSEPORT` router binary now;
  drop). Placed in `m3` because a downstream relay deployment's near-term
  blue/green rollout plans wait on these embedder seams (matching
  [m3's rule for downstream deployment plans](/quest/m3/README.md)) while
  staying out of `m1`/`m2` so it does not block the `0.22.0` cut and sorts by
  kind (additive vs API break) after the cut per
  [the questline rules](/quest/README.md).
- ✅ Improve `kuic::ConnectionIdGenerator` directly (`CidGenerator` trait
  with `generate_cid(&self)`, `validate -> bool`, deleting the factory-closure
  alias and empty `InvalidCid`, while keeping
  `RandomConnectionIdGenerator::set_shard` as the single shard encoder) and
  re-export it across `moq-tokio`, `moq-uring`, and `moq-relay` for both tokio
  and `io_uring` workers (rejected: a separate wrapper trait in `moq-tokio`; a
  narrow shard-config plus callback hook only; keeping the clunky `&mut self`
  factory closure unchanged).
- ✅ Externally bound sockets are mutually exclusive with `handoff.socket`:
  feed them into `crate::handoff::Sockets` as its single per-`Role` source and
  fail loud at `Relay` load if both are configured (rejected: allowing
  mixed-mode handoff and externally bound sockets).

Decided 2026-12-01 (maintainer, /quest-import of
[#10153](https://github.com/moq-dev/moq/issues/10153)): ✅ drop reversible
pause and resume on `Admission` and `shutdown::Trigger`, reversing the
2026-11-29 pick to make them reversible (rejected: keeping it with the closed
draft's API; keeping it with the planned API). Its only consumer was a
rollback that "un-drains" a blue/green slot still draining, which saves one
reconnect for that slot's leftover gateway publishers (RTMP, SRT, WebRTC). A
rollback restarts the draining slot cold instead. The work stays on branch
`quest/m3/embedder-slots/reversible-drain` (closed draft
[moq-dev/moq#10137](https://github.com/moq-dev/moq/pull/10137)).

## Related

- [Keep cluster routes for sessions that stay on a draining relay](/quest/m4/relay-handoff-routes.md) - cross-generation internal peer link during overlap
- [Keep WebRTC flows across a relay handoff](/quest/parked/relay-handoff-webrtc.md) - shared-port non-QUIC UDP forwarding across generations
- [A relay dials from its listening socket](/quest/0.22.x/relay-one-socket.md) - socket sharing on the tokio runtime
