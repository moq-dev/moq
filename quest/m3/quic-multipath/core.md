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
in, within [the kuic performance rule](/rs/kuic/AGENTS.md) against this
PR's merge-base: no counted row more than 1% over in instructions. Hardware
counters, instruction-cache refills, and relay timings run before release and
in the planned nightly series (not per PR).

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
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7333769005)): ✅ seven
prerequisite quests take everything that can land alone out of this PR
(rejected: splitting out only the crypto, frame, and endpoint pieces;
keeping one PR), and the hot-path splits land first, so this PR's 1% check
measures the many-path route's real cost (rejected: keeping them here). See
[the epic](/quest/m3/quic-multipath/README.md). Once they land, this PR
merges `main` and keeps the many-path route (`Conn<Many>`, `PathMap`,
`Spaces`, `PathFrames`, promotion), the path state machine in
`multipath.rs` and its hooks in `connection/mod.rs`, the public `path` API
and config, and the end-to-end, fuzz, and negotiated bench coverage. If the
1% check then fails, optimize here before landing. Of this PR's hot-path
splits, `main` kept only those a one-path count needed (the control-frame
check with its body out of line, the credit check with its accrual in a
function of its own, and STREAM frames written in place). The rest counted
under 0.1% a row without the many-path route: qlog's three guards, the
PATH_RESPONSE pops, the ACK_FREQUENCY ack search, packet number skips, the
sent history's cold eviction, the out-of-line DATAGRAM writer, `#[inline(never)]`
on `populate_packet` and on the credit accrual, `pto_count` as `u16`, and the
`#[inline]` hints on `can_send`, `packet_received`, `unprotect_header`,
`MtuDiscovery::on_acked`, and the frame writers. Re-add one only where a count
shows this PR's routes need it. An independent outside review runs on the result
before it is marked ready.

[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897) is this
quest's PR and stays it; its head `540565525` is the reference every piece
is lifted from. Once the pieces are on `main`, merge `main` into its branch
(no rebase) and resolve every file a piece rebuilt to `main`'s version, then
re-apply only the many-path hooks on top. Don't keep the PR's own copy of
code a piece owns: the frames and transport parameter and the crate-private
`path::Id`, packet
protection taking a path,
the endpoint's per-path maps and the boxed `ConnectionEventInner::Other`
([moq-dev/moq#10464](https://github.com/moq-dev/moq/pull/10464); their
`#[allow(dead_code)]` on `RetirePath`, `PathDatagram`, and `IssuedCid::path`
go once the many-path route uses them), the stack
`ResetToken`, the hot-path splits a count needed on `main`, and the client's
Initial-key discard on HANDSHAKE_DONE, which keeps held Initial keys from
becoming a remote panic once other paths exist
([moq-dev/moq#10452](https://github.com/moq-dev/moq/pull/10452)), the real-TLS rows (`endpoint_tls/*`), and
the per-path state on the one-path route
([the path route](https://github.com/moq-dev/moq/pull/10967),
[number spaces](https://github.com/moq-dev/moq/pull/11158), and
[connection IDs and ack frequency](/quest/m3/quic-multipath/path-cids.md)).
Delete the PR's own per-path nonce outright: `rs/moq-crypto/src/multipath.rs`,
the public `moq_crypto::provider::per_path`, and `tests/util.rs` wrapping
its test providers in `per_path`.
No piece rebuilds them, since kuic calls rustls's standard per-path methods
(per-path packet protection, [moq-dev/moq#10551](https://github.com/moq-dev/moq/pull/10551)) and rind-rustls
implements them since 0.23.5, so merging `main` leaves them in place without a
conflict.

Keep `main`'s `sent_with_keys` counting, which
[number spaces](https://github.com/moq-dev/moq/pull/11158) preserved: every
packet number allocated counts toward the key phase, a skipped one included.
`540565525` counts once per packet built, which fires the routine key update
one packet later for each number skipped in the phase.

What stays here, already built on the PR and reviewed there:

- **The route is taken at authenticated handshake completion, on both
  sides**, never on the server's first packet, and the one-path route
  never sees a multipath frame. Tested with Finished reordered behind 1-RTT
  packets, a close queued while Finished is outstanding, and a Retry.
- **One connection ID per unopened path**, topped up to the usual count
  when the path opens (RFC 10069 section 3.2.1). Issuing the whole
  `active_connection_id_limit` per path was where the prototype's negotiated
  handshake cost went.
- **A path ID cannot alias path 0**: `path::Id` values from the public API,
  the endpoint, and frames convert at the boundary, and on the one-path
  route anything but path 0 is the unknown-path error.
- **No silent `receive_timestamps` mismatch** (decided 2026-12-08, maintainer,
  `/quest-plan`): ✅ fail loud in `kuic::client::Config` validation when a
  client configures both `max_paths > 0` and `receive_timestamps.is_some()`
  (since ClientHello sends both parameters before knowing whether the server
  accepts multipath), while allowing `kuic::server::Config` to set both so a
  multipath-enabled relay keeps `receive_timestamps` on every single-path
  `Conn<One>` connection. Because `rustls::quic::ServerConnection::new`
  serializes server transport parameters before parsing ClientHello, a server
  with both enabled still advertises `max_receive_timestamps_per_ack` on a
  multipath handshake; to stay wire-compatible across rolling upgrades once
  newer clients ship [PATH_ACK_RECEIVE_TIMESTAMPS](/quest/0.24/quic-multipath-receive-ts.md),
  include receive-side decoding of `PATH_ACK_RECEIVE_TIMESTAMPS` frames on
  `Conn<Many>` here (processing their per-path ACK ranges and discarding the
  trailing timestamp deltas until the follow-up consumes them), and drop
  `receive_timestamps::Log` on **both** sides (client and server) upon
  promotion to `Conn<Many>` so neither side emits timestamps on `Conn<Many>`
  until the follow-up adds per-path emission. Rejected: failing loud on server
  endpoint configs, which breaks single-path `Conn<One>` receive timestamps on
  multipath relays; silently allowing clients to combine both.

**The second compiled copy is not free, and this PR is where it arrives.**
The seam's PR cannot show this cost, so this one verifies it under
[the kuic performance rule](/rs/kuic/AGENTS.md) (exact instruction counts per
PR via `just bench-kuic count`; hardware counters and relay timing run before
release and in the planned nightly series, or on demand via
`just bench-kuic compare` as described in
[kuic-perf](/quest/m3/kuic-perf/README.md)):

- Each helper the send and receive paths call once gets a second caller
  and LLVM stops inlining it: the one-path route came out 0.5 to 0.8
  points worse than this PR's head before anything was done about it.
  Move the route-only state first, then count, and force inline only what
  a count still names. Each attribute says in a comment which row needs
  it. None may move a row of a bench that runs no connection code:
  the prototype's attributes moved `schedule` rows by -23% to +10% and
  `sent_packets` rows by 3% to 5%, and it ended with two function bodies
  duplicated to hide that.
- Watch forced inlining and `.text` growth even when Callgrind counts drop
  (hardware counters run before release and in the planned nightly series, or
  on demand with `just bench-kuic compare`). The prototype's 36 forced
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
- When running `just bench-kuic compare` (before release or on demand),
  attribute a hardware row before tuning it, against an A/A copy of each
  side. On the seam, the send rows read 9% to 11% more cycles per
  instruction than the merge-base with 0.6% more instructions, yet a
  byte-identical copy of the head's binary read 9% fewer than the head
  itself, and the refills had moved into code the seam never touched
  (`PartialDecode::new`'s doubled). Copies of one binary differed by up to
  9% here, not the 1.5% planning first saw, which is why `just bench-kuic compare`
  takes the A/A from several copies of each side
  ([the finding](https://github.com/moq-dev/moq/pull/10021#issuecomment-7297240993)).
- Before release (or on demand), run the relay over QUIC (`just bench-relay
  <base> quic`): its instruction footprint is many times a kuic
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

**Real crypto.** Hold a connection that did not negotiate to the rule's bound
on the `endpoint_tls/*` rows.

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
- Path-aware packet protection: packet numbers repeat across paths under
  one key, so the nonce includes the path ID. kuic calls rustls's standard
  per-path methods (per-path packet protection,
  [moq-dev/moq#10551](https://github.com/moq-dev/moq/pull/10551)), and
  rind-rustls implements them since 0.23.5. Advertise multipath only when the
  crypto config's `multipath()` answers true: sealing on another path panics
  on a refusal, since only a provider whose probe passed is asked to.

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

Measure under [the kuic performance rule](/rs/kuic/AGENTS.md),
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

- linux - acceptance counts instructions under Valgrind

## Required

- [Connection IDs and ack frequency per path](/quest/m3/quic-multipath/path-cids.md) - the last piece split out of this PR

## Related

- Fix dual-stack NAT rebinding, prev_path rollback, and probe gating ([moq-dev/moq#9712](https://github.com/moq-dev/moq/pull/9712)) - edits the same path code; land it first or rebase over it
- [Session keep-alive with a stale signal](https://github.com/moq-dev/moq/pull/9698) - its Stale signal becomes per path
- [An established idle QUIC connection drops what it no longer needs](/quest/m3/idle-conn-memory/quic-state.md) - boxes the Initial and Handshake spaces behind a `Spaces` type, the seam this puts per-path spaces behind; neither requires the other, so the second to land builds on the first
- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/m4/relay-fast-path/quic-engine.md) - requires this quest, rewrites the send and receive loops for both routes, and counts any remaining inline attribute again
- [Receive timestamps over multipath (PATH_ACK_RECEIVE_TIMESTAMPS)](/quest/0.24/quic-multipath-receive-ts.md) - lifts the fail-loud config guard once `PATH_ACK_RECEIVE_TIMESTAMPS` ships
