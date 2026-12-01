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
- With [keep-alive](https://github.com/moq-dev/moq/pull/9698), liveness is per path: a path
  with no reply inside `soft` stops carrying traffic, and the session turns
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
  [PR 9897](https://github.com/moq-dev/moq/pull/9897) carries that gate.
- **Measurement.** ✅ for now, the baseline below (rejected: the frozen
  `e88299b48` baseline; instruction counts alone).

Decided 2026-11-30 (maintainer, at
[that PR's pick round](https://github.com/moq-dev/moq/pull/10010#issuecomment-7283310247)):
✅ how kuic's performance is measured from here on is planned in its own
PR, [moq-dev/moq#10021](https://github.com/moq-dev/moq/pull/10021): a rule
for every kuic change in `rs/kuic/AGENTS.md`, one command for it, and the
nightly hardware series as a separate quest (rejected: landing that series
with this plan).

Decided 2026-12-01 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7310555806)):

- **One-path route.** ✅ PR 9897 lands once reviewed with its one-path pass
  as it stands, and [a layout quest](/quest/m3/quic-multipath/layout.md)
  takes the cycles left (rejected: holding the PR for a layout pass). With
  multipath off, kuic's counted instructions are at or under the merge-base
  on every row, while the receive and handshake rows read about 2.3% and
  4.6% more cycles per run, with more branch misses and front-end stalls
  but no more instruction-cache refills.
- **Negotiated budget.** ✅ a first pass: a connection that negotiated
  multipath and runs on one path spends at most 8% more instructions per
  packet received or sent than a one-path connection at the same commit,
  at a path limit of 1 or 4, and per handshake 8% more at a limit of 1 and
  35% more at 4 (rejected: 4% per packet now). Later passes drive it down,
  [the first](/quest/m4/quic-multipath-cost.md) to a figure of its own.

These counted rows hold it, each against its one-path row in the same run
(`sh/rs/instructions.sh`), measured as PR 9897 landed:

| Negotiated row | One-path row | Budget | Limit 1 | Limit 4 |
|---|---|---:|---:|---:|
| `receive_lease_negotiated::paths_{1,4}/read/streams_1[packets_2]` | `receive_lease_counted::read/streams_1[packets_2]` | 8% | +6.96% | +7.24% |
| `receive_lease_negotiated::paths_{1,4}/read/streams_16[packets_16]` | `receive_lease_counted::read/streams_16[packets_16]` | 8% | +4.26% | +4.20% |
| `send_write_negotiated::paths_{1,4}/streams_1[bytes_16384]` | `send_write_counted::streams_1[bytes_16384]` | 8% | +4.77% | +4.88% |
| `endpoint_handshake_negotiated::paths_{1,4}` | `endpoint_handshake::plaintext` | 8% at limit 1, 35% at 4 | +6.42% | +31.12% |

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
- **Wall clock.** `just bench <merge-base> quic`: the paired thread-CPU
  rounds of kuic's benches and the relay workloads over QUIC, within noise.
  The relay check is one-path traffic on both sides, since a merge-base
  cannot negotiate what its head adds.
  [Paths on Linux](/quest/m3/quic-multipath/paths-linux.md), the first
  quest whose binaries can negotiate, adds a workload that mixes one-path
  and negotiated connections and reports it for the head.
- **Real crypto.** A PR that touches packet protection or the TLS provider
  also measures a handshake and a packet seal and open with real TLS, since
  kuic's benches run on `fuzz::Plaintext`.

The remaining children run in order:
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
