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
- With liveness from the idle timeout and PING interval ([moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130)), liveness is per path: a path
  unheard past the `Stale` threshold stops carrying traffic, and the session turns
  Stale only when every path has.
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
  measured budget, and three fixes to PR 9897: one connection ID per
  unopened path, topped up when the path opens; no heap allocation per
  reset token; and the route taken at authenticated handshake completion
  on both sides, never on the server's first packet (rejected: holding
  that case to the 1% bound; a third route).
- **Cargo feature.** ✅ none (rejected: a feature on by default; off by
  default).
- **Landing.** ✅ [the route seam](https://github.com/moq-dev/moq/pull/10049) first,
  as its own PR, then PR 9897 merges `main` and adds the many-path route
  (rejected: everything in PR 9897; a new PR replacing it). With one route
  compiled, the seam's PR cannot show what a second compiled copy costs in
  inlining and instruction cache, so
  [the protocol quest](/quest/m3/quic-multipath/core.md) carries that gate.
- **Measurement.** ✅ for now, the baseline below (rejected: the frozen
  `e88299b48` baseline; instruction counts alone).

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

### Measuring a kuic change, for now

Every child of this epic that changes kuic reports these against its
merge-base with `main`, on a host kept quiet for it, holding the benchmark
lock (`bench/lock.sh`). Measured while planning, on the maintainer's `g14`
(Ryzen AI 9 HX 370); [moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010)
has the numbers behind each rule. This section is interim: the rule
[moq-dev/moq#10021](https://github.com/moq-dev/moq/pull/10021) proposes
supersedes it when it lands, and whichever of the two PRs lands second
replaces this section with a pointer to `rs/kuic/AGENTS.md`.

- **Instructions.** `sh/rs/instructions.sh compare <merge-base>` bypasses
  `mbx` for both builds. Count every row registered with the counter in kuic's
  `receive`, `streams`, `sent_packets`, and `endpoint` targets, including
  the warmed rows, the handshake, and `connection_blocked`. No row
  is more than 1% over for a connection that did not negotiate multipath.
  A row a PR adds has no count at its merge-base. Where the merge-base
  can run the workload, as it can a one-path connection on real TLS, count
  it on both sides by applying the PR's bench-only commits to the
  merge-base. A workload only the head can run, such as a negotiated
  connection, is compared at the head against the one-path rows, on its
  own budget. The rows that run no connection code (`schedule/*`,
  `sent_packets/*`) are the control: a change there means an inline
  attribute or a layout change reached a bench it was not aimed at.
- **Hardware counters.** `perf stat` on user-space events over native runs
  of the same benches (`--profile-time` on the bench binaries; swole's
  `bench` mode reads the counters itself, but only for benches on its own
  harness, which [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854)
  moves kuic's to), base and current interleaved, at least 10 repetitions,
  median and spread reported:
  - Pin every run to the same Zen 5 core (CPUs 0 to 3 on `g14`; 4 to 11 are
    Zen 5c cores with half the L3), its sibling idle.
  - At most five events a pass on `g14`: five of its six counters are free
    while the NMI watchdog holds one, and one event more multiplexes them
    all. `perf stat` shows it as a running share under 100%.
  - Count the instruction cache as `ic_cache_fill_l2` plus
    `ic_cache_fill_sys`. Two copies of one binary agree on it within 1.4%,
    and differ by up to 13% on `L1-icache-load-misses`.
  - Run each side from several copies of its binary as the A/A. Two copies
    of one binary differed by up to 1.5% in cycles per instruction while
    planning, the same way on every run, so repetitions alone understate the
    noise; on [the route seam](https://github.com/moq-dev/moq/pull/10049)
    they differed by up to 9%, and refills by up to 12%, from where the
    binary's pages landed. Compare copies of both the base and the head.
  - Cycles and instruction-cache refills per 1,000 instructions stay within
    that A/A noise. `stalled-cycles-frontend` (8% between copies),
    `branch-misses`, `L1-icache-load-misses`, and `iTLB-load-misses` (a few
    per hundred million instructions here) are reported, not gated.
  - A row outside the noise is attributed before anything is tuned: one
    build moved a row's cycles per instruction by 5% with fewer
    instructions and fewer refills than the base.
  Callgrind's simulated cache misses are a diagnostic only.
- **Code size.** `.text` of the bench binaries and of the send and receive
  paths' functions (`cargo bloat`), before and after.
- **Wall clock.** `just bench <merge-base> -- -p kuic --features fuzz --benches`
  for kuic's paired benches, and `just bench-relay <merge-base> quic` for the
  relay workloads over QUIC, both within noise.
  The relay check is one-path traffic on both sides, since a merge-base
  cannot negotiate what its head adds.
  [Paths on Linux](/quest/m3/quic-multipath/paths-linux.md), the first
  quest whose binaries can negotiate, adds a workload that mixes one-path
  and negotiated connections and reports it for the head.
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
  [the protocol](/quest/m3/quic-multipath/core.md), each rebuilt fresh from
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
API that PR 9897 does not already settle, and sends the same bytes as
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

The remaining children, in merge order (their `Required` links say what
waits for what):
[the receive path inlines `Frame`'s drop again](/quest/m3/quic-multipath/frame-drop-glue.md),
[the path route](/quest/m3/quic-multipath/path-route.md),
[number spaces](/quest/m3/quic-multipath/number-spaces.md) and
[connection IDs and ack frequency](/quest/m3/quic-multipath/path-cids.md)
(in parallel),
[the protocol](/quest/m3/quic-multipath/core.md),
[paths on Linux](/quest/m3/quic-multipath/paths-linux.md), then
[striping](/quest/m3/quic-multipath/stripe.md).

The epic's own work, once they land: a `doc/` guide to bonded contribution
that says what it needs on both ends, when a backup path carries traffic,
and how to read per-path stats.

## Related

- [QUIC address discovery](/quest/m3/quic-address-discovery.md) - reports an observed address per path
- [A relay dials from its listening socket](/quest/m3/relay-one-socket.md) - extra paths leave from the one socket too
- [A path that's back is used within an RTT](/quest/m3/quic-path-return.md) - the single-path half of surviving an outage
- [kuic's client migrates to a server's preferred address](/quest/m4/quic-preferred-address.md) - where extra paths go when a relay advertises one
