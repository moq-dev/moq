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
sends the same bytes as today and runs the one-path route
([moq-dev/moq#10049](https://github.com/moq-dev/moq/pull/10049)) with no multipath compiled
in, within [the epic's baseline](/quest/m3/quic-multipath/README.md) of this
PR's merge-base: no counted row more than 1% over in instructions, and
cycles, instruction-cache refills, and timings within noise.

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

Decided 2026-11-30 (maintainer, on
[moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010#issuecomment-7281104865));
the [epic](/quest/m3/quic-multipath/README.md) has every decision with what
it rejected. The ones this quest builds:

- ✅ The many-path route, compiled from the same source as the one-path
  route, with what only several paths need behind the route type
  (rejected: the prototype as it stood; two hand-written orchestrators).
- ✅ A connection that negotiated multipath runs the many-path route, one
  path open or several, on a budget of its own (rejected: holding it to
  the 1% bound; a third route).
- ✅ Three fixes to this PR's protocol work: one connection ID per unopened
  path, topped up when the path opens; no heap allocation per reset token;
  the route taken at authenticated handshake completion on both sides.
- ✅ No cargo feature.

Decided 2026-12-01 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)): ✅ seven
prerequisite quests take everything that can land alone out of this PR
(rejected: splitting out only the crypto, frame, and endpoint pieces;
keeping one PR), and the hot-path splits land first, so this PR's 1% check
measures the many-path route's real cost (rejected: keeping them here). See
[the epic](/quest/m3/quic-multipath/README.md). Once they land, this PR
merges `main` and keeps the many-path route (`Conn<Many>`, `PathMap`,
`Spaces`, `PathFrames`, promotion), the path state machine in
`multipath.rs` and its hooks in `connection/mod.rs`, the public `path` API
and config, and the end-to-end, fuzz, and negotiated bench coverage. If the
1% check then fails, optimize here before landing. An independent outside
review runs on the result before it is marked ready.

[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897) (head
`b2de74da6`) is this quest's PR and stays it. Its protocol work is reviewed
and carries over; what changes is where it lives. Its branch predates
[moq-dev/moq#9996](https://github.com/moq-dev/moq/pull/9996), which renamed
`rs/moq-quic` to `rs/kuic`, so the merge below also carries that rename.
Once [the route seam](https://github.com/moq-dev/moq/pull/10049) is on `main`,
merge `main` into the PR's branch (no rebase) and:

- **Reused as written**: `connection/multipath.rs`, `path.rs`, the frames
  and transport parameter, the per-path nonce in moq-crypto, the multipath,
  simulator, and property tests, the fuzz targets, the noq-proto check, and
  the benches.
- **Reused on the new base**: the per-path changes to `connection/mod.rs`,
  `spaces.rs`, `paths.rs`, `timer.rs`, and `packet_builder.rs` become the
  shared source both routes compile from. A prototype of this port was
  +82/-23 lines in `connection/mod.rs`, touched none of its roughly 200
  path lookups, and passed all 901 tests.
- **Moved behind the route type**: everything only several paths need, so
  the one-path route has the layout `main` has when this lands and the
  seam's size test still passes. That is the per-path number spaces with
  their boxed handshake pair, a path's lifecycle, status, timers, and
  stats, the path carrying data, the multipath control frames in a sent
  packet's record, and whatever a route change keeps. The prototype left
  all of it on both routes and paid for it: about 650,000 instructions on
  its large receive row sat in `spaces.rs` and `paths.rs`.
- **Rewritten**: when the route is taken, the endpoint's records, and how a
  path is named, each below.
- **Dropped**: the one-path shortcuts for timeouts and waits wherever the
  one-path route no longer needs them.

**The route is taken at authenticated handshake completion, on both
sides.** That is the one place a connection becomes established: the client
on the server's Finished, the server on the client's. It is inside a
long-header packet, so the 1-RTT loop tests nothing. The packet step that
completes the handshake returns the change to `Connection`, which moves the
connection into the many-path route before it wakes anyone, reads the rest
of the datagram, or replays the 1-RTT packets buffered until then, so the
one-path route never sees a multipath frame. The prototype instead took the
route when the peer's transport parameters arrived, which on a server is
the client's first Initial: an unauthenticated packet made it allocate the
many-path connection and issue connection IDs for every path. Nothing is
lost by waiting, since a client cannot open a path before the handshake is
confirmed. Test the change with Finished reordered behind 1-RTT packets,
with a close queued while Finished is outstanding, and after a Retry.

**One connection ID per unopened path.** `issue_path_cids` asks the
endpoint for the peer's whole `active_connection_id_limit` for every path
ID either end may open, at each end. With a path limit of 4 that is 30
extra connection IDs a handshake, each with an HMAC for its reset token,
and it is where the negotiated handshake's 76% went: the outside review
attributed 74% of the extra instructions to `Endpoint::send_new_identifiers`.
RFC 10069 section 3.2.1 asks for at least one per unused path ID. Issue
one, and top the path up to the usual count when it opens.

**No heap allocation per reset token.** `ResetToken::new` (`token.rs`)
allocates a `Vec` for each signature; sign into a buffer on the stack. This
is on `main` today and pays on every connection ID any connection issues.

**A path ID cannot alias path 0.** The seam names the one-path route's path
with a one-value type. Keep it that way through this port: `path::Id`
values from `open_path`, `abandon_path`, `path_state`, `path_stats`, and
`set_path_status`, from the endpoint, and from frames convert at the
boundary, and on the one-path route anything but path 0 is the error that
call already has for an unknown path.

**Other paths' datagrams leave the event every datagram travels in.**
This PR's third `ConnectionEventInner` variant, a boxed datagram for
another path, made the event's drop glue an out-of-line call: 13 of the 17
instructions per datagram the 16-connection `endpoint_route` rows are over
by, on either route. Return them from the endpoint some other way, so the
event is the two-variant enum `main` has. `DatagramEvent` is public and not
`non_exhaustive`, so a new variant there is an API break to report. The
prototype's second connection ID index, read only on a miss, brought
`endpoint_route` at 16 connections from 3.5% over to 2.5%, and left the
256-connection rows 12% over: count all six rows before keeping it. The
seam's PR found where most of that 12% likely came from: boxing each
connection alone moved those two rows 9.6%, all of it in glibc's heap
trimming (`systrim`, `sbrk`), with no connection code involved.

**The second compiled copy is not free, and this PR is where it arrives.**
The seam's PR cannot show this cost, so this one gates it, with
[the epic's baseline](/quest/m3/quic-multipath/README.md) in full:

- Each helper the send and receive paths call once gets a second caller
  and LLVM stops inlining it: the one-path route came out 0.5 to 0.8
  points worse than this PR's head before anything was done about it.
  Move the route-only state first, then count, and force inline only what
  a count still names. Each attribute says in a comment which row needs
  it. None may move a row of a bench that runs no connection code:
  the prototype's attributes moved `schedule` rows by -23% to +10% and
  `sent_packets` rows by 3% to 5%, and it ended with two function bodies
  duplicated to hide that.
- Count the hardware as well as Callgrind. The prototype's 36 forced
  helpers took 28% to 30% more instruction-cache refills per instruction on
  the receive and send rows, and grew the `receive` bench's `.text` by
  562 KB (15%).
- `connection_blocked` and the 64-byte write rows are where the public
  forwards show: 1% to 2.3% for the second route in the prototype.
- ✅ `Conn<One>` stays inline in `Connection`, and this PR measures it
  beside a boxed `Many` (rejected: boxing `One`, as the seam's plan
  sketched; decided on
  [moq-dev/moq#10049](https://github.com/moq-dev/moq/pull/10049#issuecomment-7297240401)).
  With one route, `Box<Conn<One>>` cut the handshake 2.95% but put seven
  rows over 1%, each in glibc's allocator: `endpoint_route` at 256
  connections 9.6%, and `connection_blocked` at churn 16 3.3%. Count the
  boxed `Many` against an inline one too, on both routes' rows.
- Attribute a hardware row before tuning it, against an A/A copy of each
  side. On the seam, the send rows read 9% to 11% more cycles per
  instruction than the merge-base with 0.6% more instructions, yet a
  byte-identical copy of the head's binary read 9% fewer than the head
  itself, and the refills had moved into code the seam never touched
  (`PartialDecode::new`'s doubled). Copies of one binary differed by up to
  9% here, not the 1.5% the baseline assumes, so compare several copies a
  side until [moq-dev/moq#10021](https://github.com/moq-dev/moq/pull/10021)'s
  rule says how ([its finding](https://github.com/moq-dev/moq/pull/10021#issuecomment-7297240993)).
- Run the relay over QUIC against the merge-base (`just bench-relay
  <merge-base> quic`): its instruction footprint is many times a kuic
  bench's, so it is where a larger hot path would cost cycles first.
- The prototype is a reference for what was tried, not a base: local
  branch `proto/quic-ext/route` at `62f4baf0d` in the maintainer's
  checkout, never merged.

**A negotiated connection has its own budget.** It is not held to the 1%
bound. With the fixes above in, count a negotiated connection on one path
against one that did not negotiate at the same commit: the receive, send,
and handshake rows, with path limits of 1 and 4. The prototype read 2.2% to
4.1% more per packet and 82% more per handshake before the fixes. Propose
the budget from that measurement as a `Maintainer:` decision on this PR,
write the accepted figure into `rs/kuic/README.md`, and add the rows to the
counted suites so the series holds it.

**Real crypto.** This PR wraps all three TLS 1.3 suites in moq-crypto's
provider and branches on path 0 in `crypto/rustls.rs`, and every kuic bench
runs on `fuzz::Plaintext`. Add a handshake and a 1-RTT seal and open with
the real provider, in a bench-only commit that also applies to the
merge-base, so both sides have the rows, and hold a connection that did not
negotiate to the baseline on them too.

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
  `*_for_path` defaults return errors (found re-reviewing [moq-dev/moq#9736](https://github.com/moq-dev/moq/pull/9736)).
  PR 9897 implements the per-path nonce once, in moq-crypto's provider,
  which wraps rind-rustls's suites and is tested against RFC 10069 section
  2.4's example; `kuic`'s `PacketKey` (`crypto/rustls.rs`) passes it the
  path ID. Keep that wrapper and its vectors as the one implementation.
  Moving it into `rind`, after which moq-crypto drops its `multipath`
  module, is the follow-up for moq-dev/rind that PR already lists.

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
- Against another implementation of RFC 10069: PR 9897's in-process check
  against a pinned noq-proto, in both roles (negotiation, a second path
  validating at both ends, a transfer surviving a cut of path 0). A
  multipath case in `test/quic-interop` needs a driver that sends from a
  second socket, which is
  [paths on Linux](/quest/m3/quic-multipath/paths-linux.md) and requires
  this quest, so the runner case is not this quest's: it is the interop
  quest PR 9897 adds, after the driver lands. Extend the frame and
  connection fuzz targets to the new frames.

Measure against [the epic's baseline](/quest/m3/quic-multipath/README.md),
at this PR's merge-base and head: with multipath off, advertised by one
end only, and negotiated with one path. Off and advertised are the same
route and both meet the bound; negotiated meets its own budget.

Verify the route change a second way: a connection that moves to the
many-path route at handshake completion sends the same bytes as one built
on it, and the kuic suite runs a second time with both ends setting
`max_paths`, so every single-path test also runs the many-path route. A
test that cannot run that way, because it counts frames the extra
connection IDs change, says so where it opts out.

Public API: additive in kuic. Wire: a QUIC transport extension,
negotiated by transport parameter and absent unless both ends opt in; no
moq-lite change.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Required

- [Per-path state on the one-path route](/quest/m3/quic-multipath/per-path-state.md) - the last of the seven pieces split out of this PR; it requires the others
- [Per-path keys in moq-crypto](/quest/m3/quic-multipath/path-nonce.md) - the keys every non-zero path seals with

## Related

- Fix dual-stack NAT rebinding, prev_path rollback, and probe gating ([moq-dev/moq#9712](https://github.com/moq-dev/moq/pull/9712)) - edits the same path code; land it first or rebase over it
- [Session keep-alive with a stale signal](https://github.com/moq-dev/moq/pull/9698) - its Stale signal becomes per path
- [An established idle QUIC connection drops what it no longer needs](/quest/m3/idle-conn-memory/quic-state.md) - boxes the Initial and Handshake spaces behind a `Spaces` type, the seam this puts per-path spaces behind; neither requires the other, so the second to land builds on the first
- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/m4/relay-fast-path/quic-engine.md) - requires this quest, rewrites the send and receive loops for both routes, and counts any remaining inline attribute again
