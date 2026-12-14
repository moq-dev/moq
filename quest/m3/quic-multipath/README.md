# QUIC multipath

## Goal

One kuic connection runs over several network paths at once, as
[RFC 10069](https://www.rfc-editor.org/rfc/rfc10069) specifies, so a
multi-homed publisher (Wi-Fi plus cellular, or several modems) bonds its
links: the session survives any one link dying with no redial, and its rate
can exceed one link's. Two kuic endpoints negotiate it in the handshake
when both opted in, and a connection that did not negotiate it is unchanged
on the wire. Linux opens extra paths first; every platform accepts them.

Non-goals: browsers and qmux sessions, which have no QUIC paths to add;
relay-to-relay links; any moq-lite or moq-transport wire change; forward
error correction; and choosing which interfaces to use, which is the
application's.

## Plan

Decided 2026-11-26 (`/quest-plan` via kixel-ai/kixel.ai). This reverses
"Multipath is deleted" from the fork plan of 2026-09-30
([moq-dev/moq#4617](https://github.com/moq-dev/moq/pull/4617)), which dropped
it because no MoQ connection negotiated it. The base stays quinn; only this
extension comes back, now with a consumer.

- ✅ Bonding: several paths carry traffic at once (rejected: failover only,
  one active path with validated standbys; dropping the work).
- ✅ Striping first: each packet goes once, on the lowest-RTT path with
  window room, and data lost on one path is retransmitted on another. The
  scheduler is designed as configurable, and
  [redundancy](/quest/m4/quic-multipath-redundancy.md) follows (rejected:
  striping with an opt-in duplicate mode now; duplicating everything, which
  multiplies bytes and adds no capacity).
- ✅ Redundancy is one later quest: a per-stream property with a connection
  default, which covers duplicating everything and mixing both (rejected: a
  connection-wide switch first and per-stream later, whose switch the second
  quest rebuilds; connection-wide only).
- ✅ Opt-in on both ends, off by default: each end sets a maximum path count
  under `[quic]` (rejected: servers accept by default while clients opt in;
  on everywhere). It changes packet numbering and acknowledgments on every
  connection that negotiates it, and a server holds connection IDs per
  allowed path for each client.
- ✅ Linux opens extra paths first. Android and iOS follow at medium
  priority, wanted more for failover than for duplication, then macOS and
  Windows at lower priority, each its own quest (rejected: Linux and macOS
  now; every platform now).
- ✅ Mechanism here, policy in the application: moq-tokio opens, closes, and
  re-roles a path on a named interface and reports each path's state and
  stats, and its client config takes a static list. Discovering interfaces,
  selection rules, and following link changes are the application's.
- ✅ m3: kixel.ai's
  [bonded uplink](https://github.com/kixel-ai/kixel.ai/blob/main/quest/m1/bond/uplink.md)
  waits on it.

Recommended, open to review:

- Port noq-proto's multipath by hand (moq-dev/noq, the same quinn lineage
  and license) rather than write it fresh, crediting it in
  `rs/kuic/README.md`. Implement RFC 10069's final codepoints only, no
  draft versions.
- The fork's quinn syncs get harder wherever multipath reshapes packet
  spaces and loss recovery. Record that under "Carried changes", so a sync
  knows which upstream fixes need adapting by hand.
- Each path keeps its own congestion controller, as `PathData` already
  does, uncoupled. Bonded links rarely share a bottleneck; revisit only if a
  shared-bottleneck measurement shows the connection taking more than its
  share.
- `Path` in moq-net is a broadcast's name. Inside kuic, `path` keeps
  QUIC's meaning; moq-tokio's public API namespaces the network path so the
  two cannot be confused.
- With liveness from the idle timeout and PING interval ([moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130)), ✅ a path
  that stops answering (no acknowledgement since its last probe timeout)
  stops carrying data, so data fails over after one probe timeout; a path
  unheard for its own idle timeout is abandoned; and the session turns
  Stale only when every path is unheard, through `main`'s one
  connection-wide stale timer, which is what moq-net's `Liveness::Stale`
  should mean (decided 2026-12-09, maintainer, on
  [moq-dev/moq#11206](https://github.com/moq-dev/moq/pull/11206#issuecomment-7545111497); rejected: a
  per-path stale threshold at twice the ping interval).
- Every path must reach the relay, and the worker, that holds the
  connection. Asked 2026-11-26, since few providers' balancers route by
  QUIC-LB:
  - A relay on its own unicast address, chosen by DNS at connect, needs
    nothing, provided the client reuses the address the handshake reached
    for every path and never resolves again per interface. A geo DNS answer
    over one network can name a different relay than over another.
  - Workers on one host are already steered by connection ID
    (`SO_REUSEPORT`), as migration needs.
  - Relays behind one anycast address or VIP forward a packet to its owner
    by the server ID in its connection ID (`[listen.lb.forward]`), so a
    plain 5-tuple balancer works for ingress and a QUIC-LB-aware one only
    saves the hop. Forwarding is ingress-only: the owner replies from the
    shared address, so the front end must pass those replies for any
    backend (direct server return or stateless), not a NAT or conntrack VIP
    that pinned the new tuple elsewhere (found re-reviewing [moq-dev/moq#9736](https://github.com/moq-dev/moq/pull/9736)).
    The io_uring runtime refuses `lb.id` today.
  - So the connection IDs issued for every path carry the same steering
    byte or server ID as the first path's. Worker steering and QUIC-LB
    server IDs are mutually exclusive today (`moq-tokio`'s `backend.rs`
    refuses both), so a deployment uses one or the other.
  - A path of the other address family goes only to the relay's
    `preferred_address` of that family, the one other address known to be
    the same relay.

Decided 2026-11-30 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7270373641)):
✅ single-path and multipath each get a route that can be optimized hard
(rejected: landing multipath with a 1.4% to 2.4% instruction cost on
connections that never use it; trimming its per-packet checks one by one; a
one-path fast path bolted onto the shared layout). Performance with
multipath off is critical, and forward error correction, alone and with
multipath, will meet the same problem.

Decided 2026-11-30 (maintainer, on
[moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010#issuecomment-7281104865),
after that PR's plan and prototypes, an independent
[counter-plan](https://github.com/moq-dev/moq/pull/10010#issuecomment-7275049458),
and an outside review of both):

- **Shape.** ✅ one source compiled per route, `Conn<R: Route>` behind the
  unchanged `Connection`. What only a route with several paths needs
  (per-path spaces, the path lifecycle, the state of a route change) sits
  behind the route type, so the one-path route has no multipath layout,
  and inlining is forced only where a count still shows the need after
  that (rejected: the prototype as it stood, with 36 forced-inline helpers
  and multipath fields on both routes; two hand-written orchestrators).
- **Routes.** ✅ two for now, one-path and many-path. Only an extension that
  changes what every packet carries or keeps earns a route; a cold-path
  extension stays outside routes, and forward error correction's place is
  for its own quest (rejected: a chain adding a route per landed
  extension; one route per combination).
- **Negotiated, one path open.** ✅ the many-path route, with its own
  measured budget: 8% per packet and 8% per handshake over the paired
  one-path row at a limit of one path (decided 2026-12-09 on
  [the many-path route](https://github.com/moq-dev/moq/pull/11208);
  rejected: 6% per packet and per handshake), and three fixes to PR 9897: one connection ID per
  unopened path, topped up when the path opens; no heap allocation per reset
  token; and the route taken at authenticated handshake completion
  on both sides, never on the server's first packet (rejected: holding
  that case to the 1% bound; a third route).
- **Cargo feature.** ✅ none (rejected: a feature on by default; off by
  default).
- **Landing.** ✅ [the route seam](https://github.com/moq-dev/moq/pull/10049) first,
  as its own PR, then PR 9897 merges `main` and adds the many-path route
  (rejected: everything in PR 9897; a new PR replacing it; superseded by
  the 2026-12-09 decision below, which rebuilds the rest in three new
  PRs). With one route
  compiled, the seam's PR cannot show what a second compiled copy costs in
  inlining and instruction cache, so
  [the many-path route](https://github.com/moq-dev/moq/pull/11208) verifies the
  instruction cost against its merge-base (hardware counters and relay timing
  run before release and in the planned nightly series, per the 2026-12-08
  decision below).
- **Measurement.** ✅ for now, the baseline below (rejected: the frozen
  `e88299b48` baseline; instruction counts alone). That baseline became
  [the kuic performance rule](/rs/kuic/AGENTS.md); see [Measuring a kuic change](#measuring-a-kuic-change).
  Superseded 2026-12-08 (maintainer, triggered by
  [moq-dev/moq#11074](https://github.com/moq-dev/moq/pull/11074)): PRs run exact
  instruction counts (`just bench-kuic count`), while hardware benchmarks
  (`just bench-kuic compare --hardware`) are planned nightly and run before
  releases rather than per PR.

Decided 2026-11-30 (maintainer, at
[that PR's pick round](https://github.com/moq-dev/moq/pull/10010#issuecomment-7283310247)):
✅ how kuic's performance is measured from here on is planned in its own
PR, [moq-dev/moq#10021](https://github.com/moq-dev/moq/pull/10021): a rule
for every kuic change in `rs/kuic/AGENTS.md`, one command for it, and the
nightly hardware series as a separate quest (rejected: landing that series
with this plan).

What that means for a deployment:

- A relay that sets `max_paths` runs every connection whose peer did not
  on the one-path route: the choice is per connection, not per endpoint or
  per build.
- A client can advertise multipath to any server. One that lacks it leaves
  the connection on the one-path route.
- A connection that negotiated multipath and has one path runs the
  many-path route. That is the bonded publisher between links, not the
  viewers a relay fans out to.

### Measuring a kuic change

Every child of this epic that changes kuic follows the Performance rule in
`rs/kuic/AGENTS.md`, with the procedure in
[the kuic-perf epic](/quest/m3/kuic-perf/README.md). A connection that
negotiated multipath is compared at the head against the one-path rows, on
its own budget. In addition:

- **Real crypto.** A PR that touches packet protection or the TLS provider
  also counts `endpoint_tls/handshake` and `endpoint_tls/one_rtt`, the only
  kuic rows on real TLS (the rest run `fuzz::Plaintext`). Both are exact
  run to run, since swole pins `getrandom` and the harness seeds every
  endpoint, but a change that draws randomness differently still moves
  them through key material, heap history, and where ACKs fall: by up to
  0.2% on `handshake` for TLS randomness, and across 16 endpoint seeds by
  up to 0.23% on `handshake` and 0.9% on `one_rtt`. Attribute such a move
  before counting it as cost.

Decided 2026-12-01 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7333769005), after an
outside review proposed the split): the protocol lands as a stack of smaller
PRs, so multipath arrives stable and secure even if it takes longer.

- ✅ Seven prerequisite quests ahead of
  [the protocol](https://github.com/moq-dev/moq/pull/11208), each rebuilt fresh from
  `main` with PR 9897's head `540565525` as the reference, not cherry-picked
  (rejected: splitting out only the crypto, frame, and endpoint pieces;
  keeping one PR). PR 9897 stays the final PR and keeps only the many-path
  route, the path state machine, the public API, and their tests.
- ✅ The one-path hot-path splits land ahead of the protocol, so its 1%
  check measures what the many-path route really costs the one-path route
  (rejected: leaving them in PR 9897, where their 2% to 3% savings hide
  that cost).
- ✅ Every piece and the final PR get an independent adversarial review by a
  second frontier model (gemini-4-neon at its highest effort, run through
  T3's Antigravity provider until `quest review` can seat it), beside the
  counted `/quest-review`. The PR fixes or declines each finding in one line
  under `## Outside review` before it is marked ready (rejected: only the
  security-sensitive pieces; the counted review alone).

Every piece meets the measurement above with multipath off, adds no public
API that PR 9897 does not already settle (as the 2026-12-09 decisions below
reshape it), and sends the same bytes as
`main` unless its quest says otherwise. Code a piece adds ahead of its
caller is either used by that piece's own tests or deferred to the PR that
calls it.

Decided 2026-12-04 (maintainer, on
[moq-dev/moq#10551](https://github.com/moq-dev/moq/pull/10551#issuecomment-7406366936)):
✅ per-path packet protection absorbs path-nonce, the piece that was to bump
rind-rustls to its per-path release. Per-path state, and so the protocol, wait
on it (rejected: a separate bump PR,
[moq-dev/moq#10465](https://github.com/moq-dev/moq/pull/10465), now closed).

Decided 2026-12-05 (maintainer, on
[moq-dev/moq#10551](https://github.com/moq-dev/moq/pull/10551)): ✅ that
release, rind-rustls 0.23.5, needs rind 0.5, and fat LTO can't link two rinds,
so a separate PR moved every crate to rind 0.5 and str0m 0.26
([moq-dev/moq#10725](https://github.com/moq-dev/moq/pull/10725)); per-path
packet protection keeps only kuic's code. This supersedes the bump half of the
decision above (rejected: carrying the whole bump in per-path packet
protection; per-version assembly labels in rind, so two rinds link side by
side).

Decided 2026-12-06 (maintainer, on
[moq-dev/moq#10787](https://github.com/moq-dev/moq/pull/10787), from an
outside analysis of the XL per-path state quest): ✅ it splits into four pieces: the receive fix it
carried lands first on its own, then the path route, then number spaces and
connection IDs with ack frequency in parallel. That order rewrites about 20
lines twice. The receive fix had moved into per-path state on 2026-12-03
only because that quest rewrote `process_payload`; it shares about five
lines with the refactor (rejected: one XL piece; the receive fix plus one
XL piece).

Decided 2026-12-09 (maintainer, through the coordinator session, on
[moq-dev/moq#11206](https://github.com/moq-dev/moq/pull/11206#issuecomment-7544188757), from an
outside analysis of the XL protocol quest against `main` at `d713dad54`):

- ✅ The protocol splits into three pieces that land one after another,
  each [L]: [the many-path route](https://github.com/moq-dev/moq/pull/11208),
  then [the path lifecycle](https://github.com/moq-dev/moq/pull/11240),
  then failover and the public API, split on 2026-12-12 (below)
  (rejected: two pieces, the second about 4.1k lines; one XL piece of about
  5.9k lines; four or five pieces, since opening and abandoning a path
  share every invariant and splitting them forces throwaway stubs).
- ✅ PR 9897 closes once this plan lands, and each piece is rebuilt fresh
  from `main` on its own quest branch with its head `540565525` as the
  reference (rejected: reusing PR 9897 for the last piece, which inherits
  its XL review floor and a large merge). This supersedes the 2026-12-01
  decision that PR 9897 stays the final PR and the 2026-11-30 Landing
  decision that PR 9897 adds the many-path route.
- ✅ The many-path route adds a path limit setter that the benches use,
  under `fuzz` and the private `_multipath` feature, so
  `just bench-kuic count` measures `Conn<Many>`'s real cost to `Conn<One>`
  from the first piece, since fat LTO would otherwise delete the
  unreachable `Conn<Many>`; the last piece deletes it when `max_paths`
  turns public (rejected: first measuring the real cost in the last piece).

Decided 2026-12-09 (maintainer, through the coordinator session after
outside advice from gemini-4-neon, on
[moq-dev/moq#11206](https://github.com/moq-dev/moq/pull/11206#issuecomment-7545111497)), each
recorded with its rejected alternatives in the piece that builds it: the
many-path route decodes PATH_ACK_RECEIVE_TIMESTAMPS and proposes the
negotiated budget from its own counts (measure first); failover and the
public API publishes PR 9897's path API with one `path::Error`,
`Open::new`, and the other changes listed there, and adds `Transmit::local`
with `#[non_exhaustive]` as one breaking change, so it and paths on Linux
(whose kuic-sock `Transmit` needs the same) land in the cycle's breaking
phase; and the stale rule above.

Decided 2026-12-12 (maintainer, on
[moq-dev/moq#11395](https://github.com/moq-dev/moq/pull/11395)): failover
and the public API land as two PRs, failover in the additive phase with
kuic's public API unchanged, and [the path API](/quest/m3/quic-multipath/path-api.md)
once the breaking phase opens, in the shapes settled on 2026-12-09
(rejected: one PR held for the breaking phase). Failover ranks a path that
answers first, then a live one, then available over backup, keeping the
current path within the best tier and picking a new one by smoothed RTT
(rejected: strict RTT order, keeping the incumbent only on exact ties);
keeps no path ID spare, so `open_path` returns `Limit` with every slot held
(rejected: reserving a slot); and holds its new row with two paths open,
one an idle backup, to the same 8% per-packet budget against its one-path
row (rejected: measure first).

The remaining children, in merge order (their `Required` links say what
waits for what), after [the many-path route](https://github.com/moq-dev/moq/pull/11208),
[the path lifecycle](https://github.com/moq-dev/moq/pull/11240), and
[failover](https://github.com/moq-dev/moq/pull/11395):
[the path API](/quest/m3/quic-multipath/path-api.md),
[paths on Linux](/quest/m3/quic-multipath/paths-linux.md), then
[striping](/quest/m3/quic-multipath/stripe.md), with
[the interop case](/quest/m3/quic-multipath/interop.md) once paths on Linux
lands. The path lifecycle and failover land in either phase; the path API
and paths on Linux land in the cycle's breaking phase.

The epic's own work, once they land: a `doc/` guide to bonded contribution
that says what it needs on both ends, when a backup path carries traffic,
and how to read per-path stats.

## Related

- [QUIC address discovery](/quest/0.22.x/quic-address-discovery.md) - reports an observed address per path
- [A relay dials from its listening socket](/quest/0.22.x/relay-one-socket.md) - extra paths leave from the one socket too
- [An outage's losses don't hold a trunk below its rate](/quest/0.22.x/quic-path-return.md) - the single-path half of surviving an outage
- [kuic's client migrates to a server's preferred address](/quest/m4/quic-preferred-address.md) - where extra paths go when a relay advertises one
