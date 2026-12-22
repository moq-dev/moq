# [L] moq-tokio opens extra paths on Linux, and relays accept them

## Goal

On built binaries: a moq-relay whose `[quic]` config sets a maximum path
count accepts extra paths, on the tokio and io_uring runtimes, and a
moq-tokio client on Linux that set one opens a path per configured
interface, each with a role, from its one UDP socket. A session handle
opens, closes, and re-roles a path at run time and reports each path's
state and stats. `moq publish` from a host with two links keeps publishing
when its sending link is cut, with no redial. On other platforms a client
configured to open an extra path refuses to start.

## Plan

Decisions are in the [epic](/quest/0.23/quic-multipath/README.md): mechanism
here and policy in the application, Linux first, opt-in on both ends.

Recommended:

- One socket, with the egress interface chosen per packet through the
  interface index in `IP_PKTINFO` and `IPV6_PKTINFO`, which `kuic_sock::udp`
  already encodes as zero. It keeps the relay's one socket, which its
  cluster dials already share, and needs no
  privilege, where `SO_BINDTODEVICE` needs one. Confirm the kernel honors
  it for the routing lookup before building on it.
- Config nests under `[quic]` with typed fields (an interface and a role
  per entry), not `name=role` strings, per `AGENTS.md`. A setting the
  platform cannot honor stops startup. When a client sets `max_paths > 0` with
  a congestion controller whose `kongest::Factory::receive_timestamps` is
  `Some(_)` (such as `Gcc` and `Scream` after `/quest/0.24/quic-realtime.md`
  lands), skip auto-enabling `receive_timestamps` on that client so such a
  controller + `max_paths > 0` does not trip the fail-loud guard that
  `Endpoint::connect` applies to a client's config until `/quest/0.24/quic-multipath-receive-ts.md` lands; a relay
  whose controller requests them keeps `receive_timestamps` on its endpoint config so single-path
  `Conn<One>` connections keep using it while `Conn<Many>` suppresses it per
  connection.
- The session handle follows the path lifecycle enum from the
  [path API quest](/quest/0.23/quic-multipath/path-api.md), and per-path stats
  join the session's stats beside the totals.
- Every path reaches the relay that holds the connection, as the epic's
  Plan lays out. An extra path goes to the address the handshake reached,
  never to a fresh DNS answer. An interface of the other address family
  gets a path only to the relay's `preferred_address` of that family
  (`listen.preferred_v4`, `listen.preferred_v6`); with none advertised it
  gets no path, and its state says why. Cellular links are often IPv6-only,
  so this case is common.
  [RFC 10069 §2.2](https://www.rfc-editor.org/rfc/rfc10069.html#section-2.2)
  reserves the preferred-address CID for path 0 and does not guarantee
  simultaneous service at the initial and preferred addresses. Prove that
  both addresses accept the connection on our relay, with a CID issued for
  the extra path, before offering this case.
- Document in `doc/bin/relay/config.md` what each deployment needs: nothing
  on a unicast address, `[listen.lb.forward]` behind an anycast address or a
  VIP, and that an io_uring relay refuses `lb.id` and preferred addresses,
  so it accepts paths only on a unicast address of one family.
- Not in moq-ffi or JS until the
  [Android](/quest/0.24/quic-multipath-android.md) and
  [iOS](/quest/0.24/quic-multipath-ios.md) quests need it.

Tests in network namespaces, links shaped with bufferbloat: a relay and a
publisher joined by two links; the second path validates; cutting the
sending link leaves the subscriber's gap within a few probe timeouts and
the session open; a backup-role link carries almost nothing until then; a
relay without the setting leaves the client on one path; the same against
an io_uring relay; two relays behind one address with `[listen.lb.forward]`
keep a path that lands on the wrong one; an IPv6-only second link gets its
path through the preferred address. Report the gap.

This is the first quest whose binaries can negotiate multipath, so it owns
the relay half of [the kuic-perf procedure](/quest/0.22.0/kuic-perf/README.md) (step 4),
in two runs that answer different questions. The regression check is a
workload of one-path connections alone on both sides,
`just bench-relay <merge-base> quic`, within noise: a mixed run would hide
a one-path regression in the workload's total, and the merge-base cannot
negotiate the mix anyway. Then add a `bench/` relay workload that mixes
one-path and negotiated publishers on one relay and report it for the head
alone, as what a deployment pays.

Public API: additive in moq-tokio, moq-relay's config, and `moq`'s flags,
except kuic-sock's `Transmit` (`kuic_sock::udp::Transmit`, which kuic-sock
defines without depending on kuic). The driver maps each kuic transmit's
local handle to an egress interface, so that `Transmit` gains an egress
interface index of its own (`Option<u32>`, matching
`RecvMeta::interface_index`) and `#[non_exhaustive]`: it is exhaustive with
only public fields today, so like kuic's `Transmit` (decided 2026-12-09,
maintainer, on
[moq-dev/moq#11206](https://github.com/moq-dev/moq/pull/11206#issuecomment-7545111497))
this is a breaking change, and this piece lands in the cycle's breaking
phase too.
Wire: none beyond the protocol quest's.

## Hosts

- linux - interface selection and the namespace tests are Linux-only

## Required

- [kuic opens multipath to its users](/quest/0.23/quic-multipath/path-api.md) - the path API the driver exposes, after [failover](https://github.com/moq-dev/moq/pull/11395) built it crate-private
