# Transport failure drills

Media flowing on a healthy loopback proves delivery and nothing else. These
drills disrupt a live session through a real relay over real QUIC and check what
happens next: cancellation, a relay dying mid-group, a publisher coming back
under a name it already used, and bursts of small groups crossing a two-relay
cluster, with its peer link steady, flapping, or on moq-transport.

The drills themselves are ordinary Rust integration tests in
`rs/moq-relay/tests/drills.rs`, so `just check` already runs their loopback
lane (the cluster drills' simulated lane) whenever moq-relay or anything under
it changes. The impaired lane is
`#[ignore]`d there and runs nightly (see [Two lanes](#two-lanes)). This
directory holds the focused recipe, which runs both lanes, and the sensitivity
proof.

```bash
just test drill                 # the drills, plus the negative control
just test drill relay_killed    # one of them, in both lanes
just test drill impaired        # every drill over the impaired path
just test drill-sensitivity     # prove each drill fails without its fix
```

## What each drill does

Every drill records that its fault actually activated, requires the failure to
surface as a terminal result rather than a clean finish or a hang, and then
checks that what the fault owned was released.

| Drill | Fault | Recorded activation | Asserted |
|---|---|---|---|
| `cancel_under_backpressure_releases_the_reader` | A subscriber stops reading while the publisher runs ahead, then cancels | the number of unread groups queued behind the reader at the moment it cancels | everything the cancelled session was feeding closes rather than parking, and the relay still serves a subscriber that joins afterwards |
| `relay_killed_mid_group_aborts_then_resumes` | The relay's runtime is dropped mid-group: every task and socket at once, no `CONNECTION_CLOSE` | the error the interrupted group aborted with, and both reconnect loops reporting `Disconnected` | the interrupted group fails rather than reporting a clean finish, and after the relay returns the same handles resume delivery |
| `interrupted_publisher_republishes_new_content` | A publisher vanishes with no finish and no unannounce, then a new one publishes the same name | the withdrawal of the dead publisher's broadcast | the name stops being announced, and the republished name serves the new publisher's content rather than the dead one's cache |
| `bursts_cross_a_cluster` | Bursts of one-frame groups cross from an origin relay to a clustered edge relay; the subscriber reads newest-only and FETCHes every group it misses | how many groups missed the live subscription, which live groups were reset, the completed ingress burst and overflow count, and the slowest group's latency | every group arrives, live or by FETCH, within 10s of being written; a lost group fails by name (FETCH failed, FETCH unanswered, live group stalled), and the newest group comes live |
| `bursts_cross_a_flapping_peer` | The same bursts, with the peer link cut as the second burst is written and restored once the edge withdraws the route | how long the link was down before the withdrawal, and the reads and FETCHes the flap failed | the route comes back and every group still arrives within 10s of being written, or of the route's return when it arrives after it; only a failure the flap caused is retried, on the restored route, so a hang on the dead one past the relays' idle timeout or a withdrawal with the link up still fails |
| `bursts_cross_a_transport_peer` | The same bursts, with the peer and subscriber links on `moq-transport-22` | as `bursts_cross_a_cluster` | the reader recovers its gaps, including cache hits. Live delivery can satisfy a fetch without a standalone IETF FETCH |
| `lite_subscriber_max_age_skips_bufferbloat` | moq-lite-06 media at 5.12Mb/s crosses a 64kb/s link behind a finite 500ms queue, with no random loss | the propagated 100ms budget and forced queue overflow | the first backlogged group aborts after it is superseded and the newest catalog snapshot survives its budget |
| `a_stale_peer_link_drains_its_routes_until_heard` | The peer link between an edge and the origin, probed every 500ms by the edge's `[limits.peer.quic] ping_interval`, is cut inside the 10s idle timeout, then restored | how long after the cut the route drained, and after the restore it recovered | a lite-07 subscriber of the edge sees the route drain within half the idle timeout, never end, and stop draining once the link returns |
| `no_publisher_never_delivers` | none: the negative control | - | with nothing publishing, nothing is announced and no broadcast resolves |

A moq publisher is never blocked by a slow reader: `write_frame` is synchronous
and infallible, and a reader that falls behind is shed rather than waited for.
So "backpressure" in the first drill is measured as an unread backlog sitting
behind a live subscription, which is the state the cancel has to unwind.

That drill deliberately does not wait for the publisher to go idle. That
edge is the origin front's: it drops the source track when the last local
reader leaves, and is covered by moq-net's origin tests. Waiting out a
linger would make this the slowest test in the workspace; the rejoin the
drill does assert is the half of that behavior worth grading here.

The impaired cluster drills arm a one-shot ingress burst once the origin has subscribed
to the publisher, since the gate also holds the replies and credit that subscription needs.
The shaper collects datagrams on the publisher's upstream flow until they exceed
the rate bucket's burst and queue allowance, exempting them from seeded loss: the
gate also holds the acknowledgments a sender needs to replace a lost datagram, so
a gate waiting on survivors could idle the publisher out. It
accounts that batch at one instant, so scheduling gaps cannot silently drain the
fault away. Transport credit holds two bucket allowances but remains smaller than
the application burst. The first burst's newest frame also fills that window, since
a latest-only subscription may skip every earlier group. The gate completion and
actual overflow are both asserted.
The test-only control is available through moq-shaper's `test` feature; dropping
its handle discards a cancelled batch, and unrelated flows keep forwarding.

The negative control is what keeps the rest honest. Five drills prove things by
reading a frame; if the harness could report success without data moving, they
would all pass for free.

### Killing the relay

The relay runs on its own tokio runtime and is killed by dropping it. Aborting
the `run` task is not enough, because the relay accept loop spawns a task per
connection and those keep serving a relay whose accept loop is gone.

The killed relay sets `runtime.workers = "shared"`, since per-core workers close
their connections as they stop. Its dropped runtime then sends no
`CONNECTION_CLOSE`, exactly like a killed process, so the clients discover the
loss through the QUIC idle timeout. The drills set that
to two seconds (and the PING interval well inside it), which is what keeps a crash
bounded rather than fast.

The replacement relay binds a fresh ephemeral port, never the dead one's: in
those two seconds any process's ephemeral bind can take the freed port. So this
drill's clients dial a shaper in both lanes, unimpaired on loopback, and
`Shaper::retarget` points it at the replacement. The replacement starts before
the kill, while the original still holds its port, so a restart that needed
that port back fails every run.

## Two lanes

Every drill runs twice, as `<drill>::loopback` and `<drill>::impaired`
(`<drill>::simulated` and `<drill>::impaired` for the cluster drills, see
[Simulated cluster lane](#simulated-cluster-lane)). The `lanes!` and
`cluster_lanes!` macros generate both from one body, so a scenario cannot
drift between them. The impaired lane draws a fresh seed on every run, which makes it a soak
that explores the decision space rather than a merge gate, so pull requests run
only loopback and Nightly runs `just test drill impaired`. In the impaired lane every client dials a `moq-shaper` in front of the
relay instead of the relay itself. The shaper is a userspace UDP relay that
forwards each datagram, both ways, after applying the same profile:

| Impairment | Value |
|---|---|
| delay | 20ms each way, plus or minus 5ms of uniform jitter |
| loss | 5% |
| reorder | 2% skip the delay and overtake whatever is in flight |
| rate | 10 Mbit/s token bucket, 1500 byte burst, 100ms queue then tail drop |

`bursts_cross_a_cluster` shapes all three hops, the publisher's, the peer link
between the relays, and the subscriber's, each with that profile behind a
100 kbit/s bottleneck with a 50ms queue, which a burst overruns. Its impaired
lane also grants less QUIC credit than a burst needs at every endpoint: 16
concurrent streams (each group is a stream, each FETCH another) and receive
windows of a few groups, so senders wait on `MAX_STREAMS` and `MAX_DATA` under
congestion. The bottleneck sits below the rate those windows allow, so
both bind, and the drill fails unless some burst overflowed a queue. Its
simulated lane keeps the defaults.

`bursts_cross_a_flapping_peer` cuts the peer link, dropping every datagram both
ways until it is restored: with `Shaper::cut` in the impaired lane, and by
setting the simulated path's loss to 100% in the simulated lane. The cut lasts
until the subscriber sees the route withdrawn, which the relays' idle timeout
bounds, rather than for a fixed time. In the impaired lane the relays keep the
default 10s, because a short one also bounds their side of an impaired
handshake, which can go quiet for seconds between a client's backed-off
retransmits. The simulated paths have no such silence, so its relays take the
clients' 2s.

It is a datagram relay, not an HTTP or TCP proxy, neither of which can impair
QUIC. It needs no capabilities, works the same on macOS and Linux, and touches
nothing on the host; QUIC is indifferent to the extra hop.
The shaper runs on the test's runtime rather than the relay's, so killing the
relay leaves the path up, the way a network outlives the server behind it.

Every decision the shaper makes comes from one seed. Each run picks a fresh one
and prints it as `impaired: MOQ_SHAPER_SEED=...`; setting that variable replays
the same decisions. A drill with several paths seeds each one off that base.
Kernel scheduling still varies delivery timing, so the seed makes the decisions
reproducible, not the clock. Each client
draws from its own stream, numbered in the order clients first send, so
concurrent clients that race to connect can swap streams between runs.

The impairment is asserted, not assumed. The shaper counts what it lost,
throttled, delayed, and reordered, and on Linux what the kernel dropped at its own
sockets, which is not path loss. The drill prints those counters, and
`Shaper::verify` fails the run when an impairment the profile configures never
acted and the traffic makes that silence implausible (below one in 10,000). A
delay always acts, so one undelayed run fails outright, while a short run can
plausibly see no loss. A rate limit only bites on traffic that exceeds it, so
its counts are reported but never required. A profile that silently did nothing
would turn this lane into a second loopback run that passes for free.

There are no retries: a drill that only passes on loopback is a finding.

Random loss is not how real paths fail, so it may prove correctness but never
judge quality, latency or throughput; those run on a congested path (see
`test/ts/README.md`). Every drill here proves correctness: that a resource is
released, a failure surfaces, a route or publisher comes back, or every group is
recovered. The cluster drills' 10s bound on each group is a stall check, a third
of the 30s stalls of #4349, not a latency target. The lifecycle drills keep their random correctness faults. The cluster drills
instead use a fixed delay and finite rate-limit queue, with no random loss,
jitter, or reordering: the forced overflow drops datagrams. Their overflow,
credit, and per-group completion assertions establish that congestion acted
without requiring a random impairment to be drawn. The [QUIC flow-control
tests](../../rs/kuic/src/tests/mod.rs) separately drop the first
`MAX_STREAMS`, `MAX_STREAM_DATA`, and `MAX_DATA` grants, prove the sender stays
blocked, and require retransmitted grants to restore progress.

The same shaper is a binary, for putting in front of a relay from another
process. It applies one profile both ways, prints the seed at start and the
counters at exit (Ctrl-C or SIGTERM), and exits nonzero if the profile never
acted:

```bash
cargo run -p moq-shaper -- --listen 127.0.0.1:4444 --target 127.0.0.1:4443 \
    --delay 20ms --jitter 5ms --jitter-model uniform \
    --loss 0.05 --reorder 0.02 --rate 10000000 --seed 1
```

Kernel-real impairment (`netem` in a network namespace) is deliberately not
used: it is Linux only, needs `CAP_NET_ADMIN`, and the drills grade the
protocol's reaction to loss and delay, not the kernel's rendering of them.

### Simulated cluster lane

The cluster drills' gating lane runs on kio's QUIC simulator
(`moq_tokio::quic::driver::sim`), as `rs/moq-relay/tests/integration/quic_sim.rs`
does: each relay serves a relay `Connection` per session on its own simulated
host, the edge's cluster dials the origin from another, and the publisher and
subscriber bind on hosts of their own, every path clean. The whole drill runs on
`kio::clock::sim`, whose clock only advances once every task is idle.

Every session in these drills runs a 2s idle timeout. On the host clock, a
runner stalling one relay's runtime that long idles out a healthy peer link,
and the edge withdraws the route with the link up. Simulated time cannot
advance during a host stall. Each run draws a fresh schedule seed and
prints `KIO_SIM_SEED=...` on failure to replay it.

The lane builds only with moq-relay's `test-support` feature, which the gate's
workspace build turns on and `just test drill` passes; a build without it, such
as `just rs windows-test`, runs every other drill's loopback lane and skips
this one.

What it leaves to the nightly impaired lane: the relays here are a cluster and
a relay `Connection` per accepted session, not `Relay::run` built from a
`Config`, so the binary's config, listener, and cluster wiring run only on real
sockets. In both lanes the edge dials and redials from its listener. The
simulator cuts the path between the two listeners in both directions.

## Sensitivity

The Nightly workflow runs all mutations, so patches that stop applying and drills
that stop detecting their recovery failures fail CI. `just check` also runs
`--apply-only` whenever Rust or this directory changes, so a patch that no longer
applies fails `just ci` and the landing gate for the PR that moved its code rather
than the next nightly.

Pull requests do not run the mutations: the drills' sockets still run on the host
clock, so load can change the outcome.

`sensitivity.sh` removes one recovery behavior at a time and requires the drill
covering it to fail. Each mutation is a patch under `mutations/`, applied to a
disposable copy of the tree; the checkout it runs from is never modified.

```bash
just test drill-sensitivity --list
just test drill-sensitivity reconnect-stops-after-session-loss
```

Recovery mutations use the faster `loopback` lane, or `simulated` for the
cluster drills. The ingress activation mutation uses `impaired`, where that
fault is armed. The max-age and stale-peer drills each use their own shaped
socket path. The no-publisher negative control has no recovery to remove.

| Mutation | Removes | Drill that must fail |
|---|---|---|
| `subscriber-leaks-broadcasts` | releasing the broadcasts a subscribing session fed when that session ends | `cancel_under_backpressure_releases_the_reader::loopback` |
| `reconnect-stops-after-session-loss` | redialing after an established session is lost | `relay_killed_mid_group_aborts_then_resumes::loopback` |
| `relay-withdraws-lost-publisher` | withdrawing a publisher's announcements when its session is lost | `interrupted_publisher_republishes_new_content::loopback` |
| `ingress-burst-never-collected` | collecting the deliberately armed ingress burst; natural shaping still runs | `bursts_cross_a_cluster::impaired` |
| `fills-never-asked` | asking upstream for a group a fill owes: on lite-07 through the subscription's ranges, or a `Recovery` subscription for a group it already accounted for or dropped as stale | `bursts_cross_a_cluster::simulated` |
| `peer-link-never-redialed` | redialing a cluster peer after its link is lost | `bursts_cross_a_flapping_peer::simulated` |
| `cached-fetch-never-answered` | returning an already cached group to a one-group fetch | `bursts_cross_a_transport_peer::simulated` |
| `superseded-groups-never-expire` | expiring superseded groups by wall or presentation time while queued or in flight | `lite_subscriber_max_age_skips_bufferbloat` |
| `stale-session-never-demoted` | ranking a stale session's routes as draining | `a_stale_peer_link_drains_its_routes_until_heard` |

The `quic-` mutations break one of QUIC's rules in kuic while data still
arrives, and require kuic's rule checker (`kuic::sim::Rules` and the
congestion window check in its test `Pair`) to fail the test that shows it.
Their `# package:` and `# target:` headers point the script at kuic's unit
tests instead of the relay drills.

| Mutation | Breaks | Test that must fail |
|---|---|---|
| `quic-amplification-full-datagram` | RFC 9000 §8.1: a server sends an unvalidated address at most three times what it received | `tests::long_header_packets_fit_a_large_mtu` |
| `quic-client-initial-unpadded` | RFC 9000 §14.1: a client pads each datagram carrying an Initial to 1200 bytes | `tests::sim::random_workloads` |
| `quic-coalesced-cid-mismatch` | RFC 9000 §12.2: coalesced packets share one connection ID | `tests::sim::random_workloads` |
| `quic-long-header-length-overrun` | RFC 9000 §17.2: every long header parses within its datagram | `tests::sim::random_workloads` |
| `quic-congestion-window-ignored` | RFC 9002 §7: bytes in flight stay within the congestion window | `tests::sim::random_workloads` |

A mutated tree that fails to compile is a failure of the proof, not a pass: a
compile error shows the patch touched something, not that the drill was
watching. So is a drill that fails for a reason other than the one its mutation
names, which is why each patch declares the message its failure must carry.
The script runs every drill through nextest, whose process-level timeout also
terminates a mutation that wedges outside the drill's own Tokio timeouts.

Adding one: write the patch (a `git diff` of the behavior removed), give it the
two headers (four for a test outside the drills), and add a row above.

## What is underneath

A drill exercises a primitive end to end; the wire it rides is covered by the
fuzz targets. When a drill fails, these are where the mechanism is pinned.

| Drill | Fuzz coverage |
|---|---|
| cancel under backpressure | `lite` (`SUBSCRIBE` / `SUBSCRIBE_UPDATE` encodings) |
| relay killed mid-group | `lite` and `ietf` (a truncated stream must fail to decode, never decode into something else), regression `ietf/subscribe-absolute-filter` |
| interrupted publisher republishes | `path` (the broadcast name is a path: normalization, prefixes, and the wire round-trip) |
| bursts across a cluster, steady, flapping, or on moq-transport | `lite` (`FETCH` encodings) |

Run them with `just rs fuzz <target>`. The committed fuzz
findings under `rs/moq-net/fuzz/regressions/` replay on stable as part of
`just check`, so a crash a drill leads you to belongs there rather than in a
corpus nobody replays.

## Not covered here

- CI lane scheduling.
