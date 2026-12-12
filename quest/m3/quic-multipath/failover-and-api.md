# [L] kuic moves traffic off a silent path and opens multipath to its users

## Goal

Each path of a kuic connection has a role, available or backup, that the
peer learns. Traffic rides the best available path and moves to another
when that path stops answering, so a transfer survives a silent cut of its
path with no new handshake, and a backup path carries traffic only while no
available path is alive, kept reachable meanwhile by a bounded keep-alive.
kuic's public API gains multipath: the path limit in `transport::Config`,
the `path` module, `Connection`'s path methods and per-path stats, the
RFC 10069 frame counters, and `Transmit`'s local handle, the one breaking
change, so this piece lands in the cycle's breaking phase. A connection that
negotiated multipath meets its own instruction budget, recorded in
`rs/kuic/README.md`, and one that did not sends the same bytes as before
the protocol and stays within
[the kuic performance rule](/rs/kuic/AGENTS.md)'s 1% bound.

This is the sans-IO crate and its simulator only. Drivers, config, and
built binaries are [paths on Linux](/quest/m3/quic-multipath/paths-linux.md);
sending on several paths at once is
[striping](/quest/m3/quic-multipath/stripe.md).

## Plan

The last of the three pieces the multipath protocol split into on
2026-12-09 (maintainer; see
[the many-path route](https://github.com/moq-dev/moq/pull/11208)), rebuilt
fresh from `main` with
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)'s head
`540565525` as the reference. It finishes what
[PR 9897](https://github.com/moq-dev/moq/pull/9897) set out to deliver, the
one-connection-over-several-paths Goal the
[epic](/quest/m3/quic-multipath/README.md) states.

Lift from `540565525`:

- Roles: `Path::is_backup`, `set_path_status`, `received_path_status`
  (ignoring one older than the last, RFC 10069 section 4.3), PATH_STATUS in
  `populate_multipath`, and the `PathStatus` arm in `process_payload`. A
  path that carries no data already sends only its own frames (the path
  lifecycle); a backup is such a path while an available one lives.
- Choosing a path: `choose_data_path` and `choose_among_paths`, ranking an
  open, live path by whether it is answering, then available over backup,
  then RTT, and replacing the path lifecycle's interim choice and its
  `#[cfg(test)]` data path helper, whose tests move to PATH_STATUS as the
  reference has them.
- Moving off a path: `Path::is_answering`, and the first-PTO switch and
  resend in `on_loss_detection_timeout`, which the path route deferred here
  ([moq-dev/moq#10967](https://github.com/moq-dev/moq/pull/10967)), with
  `datagrams().drop_oversized()` when the data path changes. The first
  probe timeout on the sending path also sends on another live path, and
  what a path that stopped answering had in flight goes again on the new
  one through the path lifecycle's `NumberSpace::resend_in_flight` (RFC
  10069 section 5.7).
- The public API (see the 2026-12-09 decisions below): `pub mod path`
  (`Id` with `index` and `Display`, `Status`, `Local`, `Open`, `State`,
  `Reason`, `Event`, `Error`), `transport::Config::max_paths:
  Option<NonZeroU8>`, `Transmit::local`, `Connection::{open_path,
  set_path_status, abandon_path, path_state, paths, max_paths,
  poll_path_event, path_stats}` with `poll_path_event` coalescing and
  `path_stats` per path beside `Stats::path`, which stays one aggregate
  over every path and whose doc now links `Connection::path_stats` (the
  path lifecycle leaves the link out while `path_stats` is crate-private,
  so `cargo doc -D warnings` passes), and the five `FrameStats` counters for RFC 10069 frames
  that the frames piece left to the protocol
  ([moq-dev/moq#10451](https://github.com/moq-dev/moq/pull/10451)). The
  earlier pieces already added the rest PR 9897 settled:
  `ConfigError::Multipath` (the many-path route) and the four abandon codes
  with `From<TransportErrorCode> for VarInt` (the path lifecycle). Path IDs
  from the API convert at the boundary, so none aliases path 0. Delete the
  many-path route's `fuzz::set_max_paths` and `fuzz::max_paths`, so the
  benches use the public field and `Connection::max_paths`, with the private
  `_multipath` feature that gates them (its entry in `rs/kuic/Cargo.toml`,
  kuic's own dev-dependency features, `rs/Cargo.nix`, and the `max_paths`
  doc and `rs/justfile` comment that name it), and every
  `#[allow(dead_code)]` left in `frame.rs`.
- Before `max_paths` turns public, cache the TLS provider's `multipath()`
  answer per provider rather than per config: a server asks it once per
  endpoint, but a client asks it once per `client::Config`, so one that
  builds a config per dial pays the probe (about 248K instructions) on
  every dial. `endpoint_tls::handshake` reads +6.23% (server advertising
  a limit) and +6.15% (client) for that probe on the many-path route,
  which the maintainer accepted there on 2026-12-09 on the condition that
  this piece caches it
  ([moq-dev/moq#11208](https://github.com/moq-dev/moq/pull/11208); rejected:
  caching it in the many-path route).
- `rs/kuic/README.md`: roles and failover in the Multipath section, the
  in-process noq-proto check and what it covers, and a Carried changes
  entry for the first-PTO resend.

Decided 2026-12-09 (maintainer, through the coordinator session after
outside advice from gemini-4-neon, on
[moq-dev/moq#11206](https://github.com/moq-dev/moq/pull/11206#issuecomment-7545111497)):

- ✅ **The public path API keeps PR 9897's shape** (the bullet above) with
  these changes, all in multipath-only types, which the path lifecycle
  builds crate-private and this piece publishes: one `#[non_exhaustive]`
  `path::Error` replaces `OpenError`, `StatusError`, and `AbandonError`,
  its connection-closed variant named `ConnectionLost`; `path::Open` is
  `#[non_exhaustive]`, built with `Open::new(local, remote)`, its `status`
  defaulting to Available and writable; `Reason::Remote` carries a
  `TransportErrorCode`, not a `VarInt`; `Connection::max_paths()` returns
  `Option<NonZeroU8>`; `path::Local` derives `Ord`; and abandoning a path
  ends its congestion wait at `now` (the path lifecycle). `Transmit`,
  `path::Open`, `path::Error`, `path::Reason`, and `path::Event` are
  `#[non_exhaustive]`; `path::State`, `path::Status`, `path::Id`,
  `path::Local`, and `TransportErrorCode` are not. That drops PR 9897's
  `#[non_exhaustive]` on `path::State`: it is a closed lifecycle, and a new
  phase must break drivers' and FFI's builds (rejected: publishing PR
  9897's API unchanged; `#[non_exhaustive]` on every public type).
- ✅ **`Transmit` gains `pub local: Option<path::Local>` and
  `#[non_exhaustive]` as one breaking change**, so this piece lands in the
  cycle's breaking phase, and its PR's title takes a `!`. `Transmit` is
  exhaustive with only public fields and kuic 0.1.0 is on crates.io, so
  any new field is a break that Nightly's `api-diff --deny` refuses while
  `version.json`'s phase is additive. It gets no constructor. The handle
  is an `Option` because stateless replies, one-path connections, path 0,
  and paths the server accepted have no local end the caller assigned, and
  a sentinel `Local` would break the no-sentinel rule. Paths on Linux
  lands in the breaking phase too, since kuic-sock's `Transmit` needs the
  same (rejected: a `poll_transmit` per path, which hands scheduling to the
  driver at O(paths) polls; returning `path::Id`, which needs a per-packet
  map in the driver, whose IDs are never reused and which stateless replies
  lack; an additive side channel or a second poll method).
- ✅ **The stale rule:** data is steered by `Path::is_answering()`, so it
  fails over after one probe timeout; a path is abandoned on its own idle
  timeout (the path lifecycle); and `main`'s single connection-wide
  `Timer::Stale` and `is_stale()` stay, since they already fire only when
  every path is unheard, which is what moq-net's `Liveness::Stale` should
  mean. The epic's and striping's wording follow it (rejected: a per-path
  stale threshold at twice the ping interval, which fails over only after
  18 s if it replaces `is_answering`, adds redundant timers beside it, and
  misreads striping's cross-path ACKs).

Build the backup's keep-alive on `main`'s model, since the reference's
`Liveness`, `KeepAlive`, and `Timer::Silent` are gone
([moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130)) and stay
gone. A live backup path with nothing in flight has no loss-detection
deadline, so its NAT mapping or idle deadline would lapse before the
primary fails. The path lifecycle already arms each open path's
`PathTimer::KeepAlive` from that path's own last hearing, and `probe`
queues its PING, so a backup's keep-alive is the probe interval every path
gets and no other timer: `transport::ping_interval` derives it at 3/10 of
the idle timeout, under half of it, and `Limits::ping_interval` is where an
application whose NAT binding lives shorter sets it lower (kuic knows no
NAT timeout of its own). Only a packet received on a path resets its idle
deadline (the path lifecycle), so a backup whose PINGs go unanswered is
still abandoned. Staleness follows the stale rule above.

**A negotiated connection has its own budget**, not the 1% bound. Count a
negotiated connection on one path against one that did not negotiate at the
same commit, on the receive, send, and handshake rows at path limits of one
and four (the prototype read 2.2% to 4.1% more per packet and 82% more per
handshake before the many-path route's fixes); hold the `*_negotiated` rows,
which `bench/kuic.py` compares with their paired one-path rows at the head
rather than the merge-base (the many-path route), to the budget the
maintainer set from
[the many-path route](https://github.com/moq-dev/moq/pull/11208)'s and the
path lifecycle's counts (measure first, decided 2026-12-09): 8% per packet and 8% per
handshake at a limit of one path (rejected: 6% per packet and per
handshake), and the path lifecycle's figure at four. Keep the rows in the
counted suites so the series holds it. The maintainer's 2026-12-01
decision calls this a first pass that later optimization drives down; this
piece's PR files that pass as the quest guide's Follow-ups say (the
reference drafted it as `quest/m4/quic-multipath-cost.md`).

Verify:

- The whole kuic suite, plain and through `just rs kuic-many`; every drill
  mutation still trips; `one_path_layout` holds; and
  `just test interop --all`, since this piece makes the extension
  reachable from outside kuic.
- `just bench-kuic count` at this piece's merge-base and head, with
  multipath off, advertised by one end only, and negotiated on one path.
  Off and advertised are the same route and meet the 1% bound, the
  `endpoint_tls/*` rows included; negotiated meets its budget against the
  paired one-path rows, as `bench/kuic.py` checks it.
- Its own tests, on the seeded sim with mocked time and bufferbloat-shaped
  links: a silent cut of the sending path moves the transfer within a few
  probe timeouts, from either end, including after the backup sat idle past
  the NAT timeout; a backup path stays idle while an available one lives;
  data left on a path that then dies is sent again; PATH_STATUS needs
  multipath, one that arrives before its path's connection IDs is kept,
  and one sent to a spurious address is sent again; and status changes
  after a close are refused.
- A second way: the property test gains cuts, heals, and status changes
  (the reference's whole `mod schedules`), still checking that every
  stream arrives once and in order, the connection never deadlocks, and
  memory stays within the bound; the connection fuzz target gains the
  reference's `PathStatus` op; and the in-process check against a pinned
  noq-proto runs in both roles: negotiation, a second path validating at
  both ends, and a transfer surviving a cut of path 0.

A multipath case in `test/quic-interop` needs a driver that sends from a
second socket, which is [paths on Linux](/quest/m3/quic-multipath/paths-linux.md),
so the runner case is not this piece's: its PR files it as the quest
guide's Follow-ups say, to start after that driver lands (the reference
drafted `quest/m3/quic-multipath/interop.md`, and the maintainer left the
choice of picoquic as its peer open on 2026-11-29).

Left to this piece by the path lifecycle's bug hunts
(https://github.com/moq-dev/moq/pull/11240), each a case its ranking and
failover handle:

- Crossing abandons close an honest connection with `NO_VIABLE_PATH`.
  `on_path_idle` counts a validated but silent path as live, so in a total
  outage each end keeps the path it heard last; when those differ and the
  links heal just before the idle timeout, each receives PATH_ABANDON for
  its last path and closes. Two applications abandoning different paths
  at once do the same. Failover keeps the last path heard open until
  another is heard, or ranks the path the peer still uses first.
- An abandon ahead of the peer's validation closes an honest connection
  with `NO_VIABLE_PATH` too (the round-4 outside review, claude-fable-5-2,
  in under 0.1% of lossy honest runs): a client abandons path 0 once it
  sees path 1 live, while the server still validates path 1, and the
  server's validation then fails, leaving it no path. Failover should not
  abandon the path it leaves until the peer has validated the one it moves
  to.
- `open_path` returns `Limit` when every slot is held by dead or draining
  paths: one dead open path and abandoned paths waiting on a PATH_ABANDON
  that cannot get through leave a client unable to open a path on a
  healthy network. A double failure; consider a path ID held spare for
  failover.
- Handshake CRYPTO goes out only on the data path, so ranking a path but 0
  first before the handshake is confirmed stalls it (only the test-only
  `set_data_path` can today): ranking keeps path 0 the data path until
  confirmation.
- The data path can sit in the rebinding stall that
  `quest/0.22.0/kuic-rebinding-challenge-stall.md` fixes (on
  https://github.com/moq-dev/moq/pull/11248): after a client rebinds and
  sends only small packets, the server's PATH_CHALLENGE waits on the pacer
  while a lone ACK spends the anti-amplification budget, validation falls
  back to the address the client left, and server-to-client data stops
  while both ends stay alive. Pre-existing on `main`, on one path too.
- A CONNECTION_CLOSE goes out only on the data path, which moves only once
  it is abandoned, so a close while the data path is silent and another
  path is live is lost, and the peer waits out its own idle timeout (the
  counted review, claude-fable-5-2). Failover sends the close on a path
  that answers.
- With two paths open and none abandoned, every 1-RTT packet still calls
  the `#[cold]` `populate_abandoned_acks` twice and every transmit goes
  through the `#[cold]` `transmit_paths`, which the `*_negotiated4` rows,
  holding one path open, cannot show (the counted review). Before the path
  API publishes, gate the abandoned-path ACK calls on an abandoned path
  existing, keep `transmit_paths` for every open path (it carries their
  challenges and frames, so a gated one could not validate a new path),
  and count a row with two paths open to measure what it costs.

The outside review covers the public API's durability, failover, the
backup keep-alive and per-path liveness on `main`'s keep-alive model, the
property test and fuzz target, and the negotiated budget.

Public API: breaking in kuic, for `Transmit` alone (its local handle and
`#[non_exhaustive]`), landing in the breaking phase, its PR's Impact section saying how a
driver migrates for the breaking cut's `MIGRATE.md` audit; the rest is
additive, since `transport::Config`,
`FrameStats`, and `ConfigError` are `#[non_exhaustive]` and the `path`
module is new. Wire: a QUIC transport extension, negotiated
by transport parameter and absent unless both ends opt in; no moq-lite
change.

## Hosts

- linux - acceptance counts instructions under Valgrind

## Related

- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/m4/relay-fast-path/quic-engine.md) - requires this piece, rewrites the send and receive loops for both routes, and counts any remaining inline attribute again
