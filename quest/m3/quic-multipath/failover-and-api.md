# [L] kuic moves traffic off a silent path and opens multipath to its users

## Goal

Each path of a kuic connection has a role, available or backup, that the
peer learns. Traffic rides the best available path and moves to another
when that path stops answering, so a transfer survives a silent cut of its
path with no new handshake, and a backup path carries traffic only while no
available path is alive, kept reachable meanwhile by a bounded keep-alive.
kuic's public API gains multipath: the path limit in `transport::Config`,
the `path` module, `Transmit`'s local handle, `Connection`'s path methods
and per-path stats, and the RFC 10069 frame counters. A connection that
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
[the many-path route](/quest/m3/quic-multipath/many-route.md)), rebuilt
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
- The public API, as PR 9897 settled it (its confirmation waits; see
  Waiting): `pub mod path` (`Id` with `index` and `Display`, `Status`,
  `Local`, `Open`, `State`, `Reason`, `Event`, `OpenError`, `StatusError`,
  `AbandonError`), `transport::Config::max_paths: Option<NonZeroU8>`,
  `Transmit::local` as a public field (how that break lands waits; see
  Waiting), `Connection::{open_path,
  set_path_status, abandon_path, path_state, paths, max_paths,
  poll_path_event, path_stats}` with `path_stats` per path beside
  `Stats::path`, which stays one aggregate over every path, and the five
  `FrameStats` counters for RFC 10069 frames that the frames piece left to
  the protocol ([moq-dev/moq#10451](https://github.com/moq-dev/moq/pull/10451)).
  The earlier pieces already added the rest PR 9897 settled:
  `ConfigError::Multipath` (the many-path route) and the four abandon codes
  with `From<TransportErrorCode> for VarInt` (the path lifecycle). Path IDs
  from the API convert at the boundary, so none aliases path 0. Delete the
  many-path route's `#[cfg(feature = "fuzz")]` setter and getter, so the
  benches use the public field and `Connection::max_paths`, and every
  `#[allow(dead_code)]` left in `frame.rs`.
- `rs/kuic/README.md`: roles and failover in the Multipath section, the
  in-process noq-proto check and what it covers, and a Carried changes
  entry for the first-PTO resend.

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
still abandoned. How a path's staleness steers data and
`Connection::is_stale` waits on the maintainer (Waiting); once settled,
this piece brings the epic's per-path liveness line and
[striping](/quest/m3/quic-multipath/stripe.md)'s mention of a per-path
stale deadline in line with it.

**A negotiated connection has its own budget**, not the 1% bound. Count a
negotiated connection on one path against one that did not negotiate at the
same commit, on the receive, send, and handshake rows at path limits of one
and four (the prototype read 2.2% to 4.1% more per packet and 82% more per
handshake before the many-path route's fixes); hold the `*_negotiated` rows
to the budget the maintainer confirms (on
[the many-path route](/quest/m3/quic-multipath/many-route.md)'s Waiting),
write it into `rs/kuic/README.md`, and keep the rows in
the counted suites so the series holds it. The maintainer's 2026-12-01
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
  `endpoint_tls/*` rows included; negotiated meets its budget.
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

The outside review covers the public API's durability, failover, the
backup keep-alive and per-path liveness on `main`'s keep-alive model, the
property test and fuzz target, and the negotiated budget.

Public API: additive in kuic, but for `Transmit::local`: `Transmit` is
exhaustive with only public fields, and kuic 0.1.0 is on crates.io, so a
new field is a semver break that Nightly's `api-diff --deny` refuses while
`version.json`'s phase is additive (Waiting). `transport::Config`,
`FrameStats`, and `ConfigError` are `#[non_exhaustive]`, so their additions
are not. Wire: a QUIC transport extension, negotiated
by transport parameter and absent unless both ends opt in; no moq-lite
change.

## Hosts

- linux - acceptance counts instructions under Valgrind

## Waiting

- Maintainer: the epic recommends that liveness be per path: "a path unheard past the `Stale` threshold stops carrying traffic, and the session turns Stale only when every path has". `main` now keeps one connection-wide `stale: bool` that `Timer::Stale` sets once the peer goes unheard on every path for twice the probe interval, while PR 9897 steered data by `Path::is_answering` (no probe timeout since the peer last answered on that path) on a model `main` has since replaced. Which rule does this piece build?
  - Steer by `is_answering`, abandon by the path's idle timeout, and keep `main`'s connection-wide stale signal (Recommended) - moves data within a probe timeout, adds no per-path timer, and the connection-wide signal already turns stale only when every path has gone unheard; the epic's and striping's wording follow it
  - Add a stale deadline per path at twice the probe interval, excluding a stale path from data and turning the session stale when every open path is - follows the epic's sentence literally, but adds a timer and a second liveness notion per path and moves data later than a probe timeout
- Maintainer: PR 9897 settled multipath's public kuic API through its reviews: `pub mod path` (`Id`, `Status`, `Local`, `Open`, `State`, `Reason`, `Event`, `OpenError`, `StatusError`, `AbandonError`), `transport::Config::max_paths: Option<NonZeroU8>`, `Transmit::local`, `Connection::{open_path, set_path_status, abandon_path, path_state, paths, max_paths, poll_path_event, path_stats}` (per-path stats beside the aggregate `Stats::path`), five `FrameStats` counters, `ConfigError::Multipath`, and four transport error codes with `From<TransportErrorCode> for VarInt` (the last two land earlier, with the many-path route and the path lifecycle), with a client opening a path once the handshake completes (decided 2026-12-01). Does that shape still stand as this piece publishes it?
  - Keep it as PR 9897 settled it (Recommended) - reviewed in that PR's rounds and by its outside review, and paths on Linux and the platform quests already plan against it
  - Review the shape again in this piece's PR before it turns public - a chance to rename or regroup while nothing outside kuic calls it, at the cost of a design round and possible churn in the quests that plan against it

- Maintainer: PR 9897 settled the local handle as a public field, `Transmit::local`, but `Transmit` (`rs/kuic/src/lib.rs`) is exhaustive with only public fields, and kuic 0.1.0 is on crates.io, so adding any field is a semver break. While `version.json`'s phase is additive, Nightly's `api-diff --deny` refuses it, and AGENTS.md defers in-place changes to the breaking phase. The path lifecycle keeps the handle crate-private beside each `Transmit`, so only this piece meets it. How does it go public?
  - Add `local` and `#[non_exhaustive]` to `Transmit` as one break, landing this piece in the cycle's breaking phase (Recommended) - the settled shape, and later fields stop being breaks; paths on Linux, which needs the handle, waits for that phase too
  - Land the rest of this piece additively and the field alone in the breaking phase - multipath turns public sooner, but no driver can send on a second path until the field lands, so it buys little and costs a separate PR
  - A non-breaking shape, such as a `Connection` method reporting the handle of the last `Transmit` - lands additively now, but splits one datagram's metadata across two calls, a shape the settled API rejected

## Required

- [kuic opens, validates, and abandons extra paths](/quest/m3/quic-multipath/path-lifecycle.md) - several paths with their own IDs, validation, and abandonment

## Related

- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/m4/relay-fast-path/quic-engine.md) - requires this piece, rewrites the send and receive loops for both routes, and counts any remaining inline attribute again
