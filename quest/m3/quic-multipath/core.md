# [XL] kuic carries one connection over several paths

## Goal

Two kuic endpoints that each set a maximum path count negotiate
[RFC 10069](https://www.rfc-editor.org/rfc/rfc10069), and the client opens,
validates, and abandons paths on a live connection. Each path has its own
packet numbers, acknowledgments, loss recovery, congestion controller, MTU
discovery, and connection IDs, and a role, available or backup, that the
peer learns. Traffic rides the best available path and moves to another
when that path stops answering, so a transfer survives a silent cut of its
path with no new handshake; a backup path carries traffic only while no
available path is alive. A connection that did not negotiate multipath
sends the same bytes as today and runs
[the route](/quest/m3/quic-multipath/routes.md) with no multipath compiled
in: within 1% of `e88299b48` in Callgrind instructions on `benches/receive`,
`benches/streams`, `benches/sent_packets`, and a handshake, with timings
within noise.

This is the sans-IO crate and its simulator only. Drivers, config, and
built binaries are
[paths on Linux](/quest/m3/quic-multipath/paths-linux.md); sending on
several paths at once is [striping](/quest/m3/quic-multipath/stripe.md).

## Plan

Decisions are in the [epic](/quest/m3/quic-multipath/README.md): opt-in on
both ends, off by default, RFC 10069's final codepoints, and a port of
noq-proto's implementation by hand.

Decided 2026-11-30 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7270373641)):
✅ re-plan with a separate single-path route (rejected: landing with the 1.4%
to 2.4% instruction cost on connections that never use multipath; trimming
the per-packet checks one by one; a one-path fast path bolted onto the
shared layout). Earlier on the same PR: ✅ hold it until a one-path
connection costs what it did (rejected: land with a follow-up quest), and
the split of `Connection` into a core plus per-path state was measured at
0.1% and reverted, so it is not the way back.

[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897) (head
`b2de74da6`) is this quest's PR and stays it. Its protocol work is reviewed
and carries over; what changes is where it lives. Its branch predates
[moq-dev/moq#9996](https://github.com/moq-dev/moq/pull/9996), which renamed
`rs/moq-quic` to `rs/kuic`, so the merge below also carries that rename.
Once [the route seam](/quest/m3/quic-multipath/routes.md) is on `main`,
merge `main` into the PR's branch (no rebase) and:

- **Reused as written**: `connection/multipath.rs`, `path.rs`, the frames
  and transport parameter, the per-path nonce in moq-crypto, the multipath,
  simulator, and property tests, the fuzz targets, the noq-proto check, and
  the benches.
- **Reused on the new base**: the per-path changes to `connection/mod.rs`,
  `spaces.rs`, `paths.rs`, `timer.rs`, and `packet_builder.rs` become the
  shared source both routes compile from. `PathMap` becomes the many-path
  route's map and `Option<Box<Multipath>>` its slot; the one-path route's
  map holds one value and its slot none, so its copy loses the lookups, the
  loops over paths, and the multipath tests with the call sites unchanged.
  A prototype of this port was +82/-23 lines in `connection/mod.rs`,
  touched none of its roughly 200 path lookups, and passed all 901 tests.
- **Rewritten**: where negotiation takes effect, and the endpoint's
  records. The connection starts on the one-path route. When the peer's
  transport parameters negotiate multipath it parks the multipath state,
  stops at that packet, and the wrapper moves every field into the
  many-path copy, issues the paths' connection IDs, then hands it the rest
  of the datagram and any buffered 1-RTT packets. In the endpoint, path 0's
  connection IDs and reset token stay in the index `e88299b48` had and
  other paths' go in a second map consulted only on a miss, which the
  prototype measured at no cost to a path-0 hit.
- **Dropped**: the one-path shortcuts for timeouts and waits wherever the
  one-path copy no longer needs them, and `#[inline(never)]` on
  `Endpoint::handle` (from `2ec783536`), which cost the receive and send
  rows 0.2 to 0.35 points once the event it returns changed shape.

The second compiled copy is not free, and this PR is where it arrives.
Each helper the send and receive paths call once gets a second caller, LLVM
stops inlining it, and the one-path copy came out 0.5 to 0.8 points worse
than PR 9897's head before anything was done about it. What does it:
`#[inline(always)]` on those helpers (a plain `#[inline]` recovers almost
nothing), found a tier at a time from a Callgrind diff against
`e88299b48`; `#[inline(always)]` on every forward of the public
`Connection`; and the boxed routes the seam lands with. The prototype ended
at 36 helpers and under `e88299b48` on every row the bound names. Its list
is a starting point, not the answer: it is on the local branch
`proto/quic-ext/route` at `62f4baf0d` in the maintainer's checkout, which
is never merged. `benches/sent_packets` calls `SentPackets::insert` and
`Slots::insert` directly, so forcing those moves its rows by 3% to 5%; the
prototype duplicated the two bodies for the send path, and a cleaner split
is this PR's to find.

`endpoint_route` is not in the bound but stays 2.5% over in the prototype:
17 instructions per routed datagram, 13 of them the bench dropping an
event whose type gained a variant for other paths. Take datagrams for
other paths out of the event every connection's datagrams travel in.

A connection that negotiated multipath and stays on path 0 runs the
many-path copy and pays its cost; the planning PR's Evidence has the
figure. RFC 10069 section 2.3 lets a peer send `PATH_ACK` for path 0 from
the first 1-RTT packet, so the one-path copy cannot carry a negotiated
connection without the multipath frames compiled in. Its handshake also
costs 73% more instructions than one without multipath at PR 9897's head
(502,544 against 290,412, path limit 4). Attribute that before landing: if
it is the connection IDs issued up front for every path ID the peer may
open, section 3.2.1 asks for at least one each, not the full set.

Recommended:

- API in the crate's `poll_*` style: open a path from a local handle to a
  remote address with a role, change its role, abandon it, wait on path
  events, and read stats per path. `Stats::path` becomes one entry per path.
- A path's lifecycle is one enum whose variants carry their data
  (validating, live, abandoned with its reason), per `REVIEW.md`.
- `Transmit` names the path's local end with an opaque handle the driver
  maps to a socket and an interface. Linux can pick the interface per packet
  on one socket, while Android binds a socket per network, so the core must
  not assume either.
- Moving off a path: the first probe timeout on the sending path also sends
  on another live path, and the scheduler prefers a path that is answering.
  A path is abandoned after its own idle timeout. A live backup path with
  nothing in flight has no loss-detection deadline, so its NAT mapping or
  idle deadline would lapse before the primary fails: give each backup a
  bounded keep-alive (a `PING` under half of min(idle timeout, NAT
  timeout)) to keep its NAT mapping, and no other timer. As a per-path policy
  for abandoning an unanswered backup, only a packet received on the path
  resets its idle deadline,
  so a backup whose PINGs go unanswered is still abandoned (found re-reviewing [moq-dev/moq#9736](https://github.com/moq-dev/moq/pull/9736)).
- Bound what a peer can make this end hold by the local maximum path count:
  paths, connection IDs per path, and per-path recovery state all scale with
  it and with nothing the peer sends.
- A peer without the extension ignores the transport parameter, and the
  connection runs single-path.
- Connection IDs for every path come from the endpoint's one generator, so
  each carries the worker steering byte or QUIC-LB server ID that routes a
  packet from a new address to the connection's owner.
- Path-aware packet protection comes first: packet numbers repeat across
  paths under one key, so the nonce must include the path ID. The default
  `rind` rustls provider implements only the single-path methods, whose
  `*_for_path` defaults return errors. Implement
  `encrypt_in_place_for_path` / `decrypt_in_place_for_path` in `rind`,
  route `kuic`'s `PacketKey` (`crypto/rustls.rs`) through them with the
  path ID, and test them against the RFC vectors (found re-reviewing [moq-dev/moq#9736](https://github.com/moq-dev/moq/pull/9736)).

Verify it two ways:

- On the seeded sim with mocked time and bufferbloat-shaped links: a second
  path opens and validates; a silent cut of the sending path moves the
  transfer within a few probe timeouts, including after the backup sat idle
  past the NAT timeout; a backup path stays idle while an
  available one lives; an abandoned path's state is freed; a peer that
  exceeds the path limit is refused. A property test over random schedules
  of opens, abandons, cuts, and reordering checks every stream arrives once
  and in order, the connection never deadlocks, and memory stays within the
  bound.
- Against another implementation of RFC 10069: add a multipath case to
  `test/quic-interop` with a pinned peer that implements it (picoquic or
  noq). Extend the frame and connection fuzz targets to the new frames.

Measure the single-path cost before and after with `benches/streams`,
`receive`, `sent_packets`, and a handshake, as
[the route seam](/quest/m3/quic-multipath/routes.md) counts them: with
multipath off, advertised by one end only, and negotiated with one path.
Report all three. Off and advertised past 1% of `e88299b48` is a bug.
Count from a build that did not go through an incremental compile (see
[repeatable counts](/quest/m3/repeatable-instruction-counts.md)).

Verify the route change a second way: a connection that moves to the
many-path route at negotiation sends the same bytes as one built on it, at
every packet the move can happen on, and the kuic suite runs a second
time with both ends setting `max_paths`, so every single-path test also
runs the many-path copy. A test that cannot run that way, because it counts
frames the extra connection IDs change, says so where it opts out.

Public API: additive in kuic. Wire: a QUIC transport extension,
negotiated by transport parameter and absent unless both ends opt in; no
moq-lite change.

## Required

- [kuic compiles a connection once per route](/quest/m3/quic-multipath/routes.md) - the seam the one-path and many-path copies compile from

## Related

- Fix dual-stack NAT rebinding, prev_path rollback, and probe gating ([moq-dev/moq#9712](https://github.com/moq-dev/moq/pull/9712)) - edits the same path code; land it first or rebase over it
- [Session keep-alive with a stale signal](https://github.com/moq-dev/moq/pull/9698) - its Stale signal becomes per path
