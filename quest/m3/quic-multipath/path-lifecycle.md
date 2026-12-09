# [L] kuic opens, validates, and abandons extra paths

## Goal

On the many-path route, a kuic client opens a path to a remote address from
a local handle, the server accepts it only once a 1-RTT packet on it
authenticates, and both ends validate it. Each path gets its own connection
IDs and stateless reset token, its own congestion controller and MTU
discovery, and its own idle timeout, and every open path sends its own
acknowledgements, challenges, and probes while another carries the data.
Either end abandons a path; what it had in flight goes again on another,
it acknowledges late packets for three of the longest probe timeouts, then
frees its state, and its path ID returns once the peer has heard the
abandon. A key update works across paths. Everything a peer can make this
end hold (paths, path IDs given up, connection IDs, queued retirements,
per-path recovery state) is bounded by the local path limit, never by what
the peer sends. The path limit, opening and abandoning a path, path events,
and per-path stats stay crate-private for kuic's tests, simulator, and fuzz
targets, and a connection that did not negotiate multipath stays within
[the kuic performance rule](/rs/kuic/AGENTS.md)'s 1% bound.

## Plan

The second of the three pieces the multipath protocol split into on
2026-12-09 (maintainer; see
[the many-path route](https://github.com/moq-dev/moq/pull/11208)), rebuilt
fresh from `main` with
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)'s head
`540565525` as the reference. Opening and abandoning a path stay together
because they share every invariant (`Lifecycle::Open`, `is_open`, the
retired path IDs, `path_validation_failed`): split apart, the opening half
could not free a path that fails validation or reuse a path ID, and would
need throwaway stubs. This is the piece that parses most hostile input, so
its outside review is a security review of the whole path lifecycle.

Lift from `540565525`, leaving out PATH_STATUS, the ranking of paths, the
first-PTO failover, the backup policy, and the public path API, which are
[failover and the public API](/quest/m3/quic-multipath/failover-and-api.md)'s:

- Opening and accepting, in `multipath.rs`: `open_path`, `accept_path`,
  `authenticates`, `new_path_data` (`PathData::new` with
  `bandwidth_probe::report_target`), `new_path`, `insert_path`, and
  `path_validation_failed`. In `connection/mod.rs`: `handle_other`'s
  `PathDatagram` and `rotates()`, `handle_datagram` calling `accept_path`,
  `transmit_on`'s confirmation guard, and PATH_CHALLENGE on its path. In
  `packet.rs`: `PartialDecode::duplicate`. `PathDatagram`'s
  `#[allow(dead_code)]` goes.
- Sending on every path: `transmit`'s loop over the paths that carry no
  data, ahead of the data path, with the fold of their pacing times; the
  `data: bool` split of `transmit_on`, `space_can_send`, `can_send_1rtt`,
  and `populate_packet`, so a path that carries no data sends only its own
  acknowledgements, challenges, and probes; and `maybe_queue_probe`'s
  `data` argument, so its probe is a PING, which number spaces left to the
  protocol ([moq-dev/moq#11158](https://github.com/moq-dev/moq/pull/11158)).
  Without them a second path never sends its PATH_CHALLENGE while path 0
  carries the data.
- Connection IDs and reset tokens per path: `issue_path_cids`, `add_cids`,
  the many-path branches of `received_{path_response,new_cid,retire_cid}`,
  `received_max_path_id` issuing for the raised limit and
  `received_path_cids_blocked` reading the retired path IDs (both of which
  the many-path route lands for path 0), MAX_PATH_ID, PATHS_BLOCKED, and
  PATH_CIDS_BLOCKED in `populate_multipath`, `CidQueue::new_path`,
  `CidState::{lifetime, issued, active}`, `PendingAcks::follow`, and
  `Retransmits::retire_cids` with `MAX_PENDING_RETIRED_CIDS` scaled by the
  local path limit, as connection IDs per path left to the protocol
  ([moq-dev/moq#11159](https://github.com/moq-dev/moq/pull/11159)), which
  also left it where the many-path route keeps the other paths' reset
  tokens (`set_reset_token`, `path_reset_token`, `register_reset_token`).
  Every path but 0 uses the PATH_ forms of ACK and the connection ID
  frames, as does path 0 once abandoned (RFC 10069 sections 2.3 and 3.2).
- Abandoning: `Lifecycle` (`Open`, `Idle`, `Closing`), `abandon_path`,
  `abandon`, `last_open`, `last_live`, `on_path_idle`, `abandon_expired`,
  `discard_path`, `awaits_reply`, `retire_path_id`, `raise_path_limit`,
  `path_abandon_heard`, `reset_path_idle`, `handle_route_timeout`,
  `received_path_abandon`, PATH_ABANDON in `populate_multipath`,
  ending the abandoned path's congestion wait at `now` (decided
  2026-12-09), `NumberSpace::resend_in_flight` (which `abandon` calls, so what an
  abandoned path had in flight goes again on another path rather than wait
  on loss detection that path no longer runs), `resend_path_frames`,
  `requeue_path_frames`, `Retransmits::forget_path`,
  `PendingAcks::heard_since_sent`, and `AckFrequencyState::forget_path`. In
  `connection/mod.rs`: `transmit_on` skipping a closed path, the
  abandoned-path PATH_ACK loops, `drop_stale_frames`, `take_sent`,
  `abandons_heard`, and `requeue_path_frames` in `on_ack_received`,
  `detect_lost_packets`, and `fall_back`, `reset_path_idle` in
  `on_packet_authenticated`, `handle_route_timeout` in
  `handle_path_timeout`, the open-path filter in `reset_cid_retirement`,
  `set_loss_detection_timer` skipping closed paths, `freed_stats` in
  `stats`, and `is_idle`'s discards. `RetirePath`'s `#[allow(dead_code)]`
  goes. RFC 10069's four abandon codes (`APPLICATION_ABANDON_PATH`,
  `PATH_RESOURCE_LIMIT_REACHED`, `PATH_UNSTABLE_OR_POOR`,
  `NO_CID_AVAILABLE_FOR_PATH`) join `TransportErrorCode`'s table, with
  `From<TransportErrorCode> for VarInt` to write them.
- The longest probe timeout of the paths held (`max_pto`) replaces the data
  path's wherever a deadline is the connection's: key discard, the idle
  timeout's floor and the probe interval derived from it, the close timer,
  and an abandoned path's drain (RFC 10069 sections 2.5, 2.6, and 3.4). The
  path route used the data path's there only while it was the one path
  ([moq-dev/moq#10967](https://github.com/moq-dev/moq/pull/10967)); on the
  one-path route the fold is over one path.
- Key updates across paths: `Dedup::any`, `phase_start`,
  `DecryptPacketResult::current`, the `received &&` check in
  `decrypt_packet_body` replacing the arm number spaces left unreachable
  (`Some(_) => false`), and `update_keys` clearing `phase_start` on every
  path. The key phase still counts every packet number allocated, the
  `sent_with_keys` rule the many-path route keeps.
- ACK_FREQUENCY governs every path's acknowledgements: a received one sets
  each open path's `PendingAcks` and its max ACK delay timer, where `main`
  sets only the receiving path's, and one this end sends reaches every
  open path's congestion controller (`ack_frequency_heard`). That needs the
  reference's `populate_packet` returning the update for its caller to fan
  out, the one item on the many-path route's excluded list this piece
  restores; the count must show the one-path route unmoved by it.
- Keep-alive on several paths: `arm_keep_alive` takes the path just heard
  and re-arms only its `PathTimer::KeepAlive` and the connection's stale
  timer, re-arming every path only when the interval itself changes. On
  `main` it re-arms every path from each one's own last hearing on every
  packet, which on the many-path route puts a quiet path's deadline back in
  the past and fires its timer again for each packet another path
  receives. `send_keep_alive_probe` stops `Timer::KeepAliveProbe` only when
  no other path still has a probe the send rate cap held back.
- Path events and per-path stats, crate-private: `path::Event`,
  `poll_path_event` with `report`, the `unreported` flag, the queue of
  freed paths, and `path_stats(id)`. The waiters for path events are a
  `WaiterList` in `ManyState`, behind `Route::State`, which `report` and
  freeing a path wake, and which `Conn::lose` wakes through a route hook.
  On `Conn<One>`, `poll_path_event` registers on `Waits::closed`, since
  losing the connection is the only path event a one-path connection
  reports. Nothing multipath joins `Waits`, which every `Conn<One>` and
  QMux connection holds inline: a `WaiterList` is 56 B, and
  `one_path_layout` holds `Conn<One>` to 7,744 B. Don't lift the
  reference's `register_paths` and `wake_paths`, which share
  `Waits::closed` and so wake every waiter on the connection's loss for
  each path event (decided 2026-12-09, maintainer, on [moq-dev/moq#11206](https://github.com/moq-dev/moq/pull/11206#issuecomment-7545614703)).
  `Stats::path` stays one aggregate, summing every path's counters, freed
  paths' included, with its gauges from the data path; its doc says so
  without linking `path_stats`, which is crate-private here, so
  `cargo doc` under `RUSTDOCFLAGS="-D warnings"` (`rs/justfile`) does not
  fail on a private intra-doc link. Failover and the public API adds the
  link.
- A crate-private surface for the tests, in the shape failover and the
  public API publishes, as the maintainer decided on 2026-12-09
  ([moq-dev/moq#11206](https://github.com/moq-dev/moq/pull/11206#issuecomment-7545111497)): `path::Local`
  deriving `Ord`; `path::Open` built with `Open::new(local, remote)` (its
  status is failover's); `path::State` as a closed lifecycle; `path::Reason`
  whose `Remote` carries a `TransportErrorCode`, not a `VarInt`; and one
  `path::Error` in place of PR 9897's `OpenError` and `AbandonError`, its
  connection-closed variant named `ConnectionLost`. Also
  `Connection::{open_path, abandon_path, path_state, paths}`, and
  `tests/util.rs`'s `ExtraPath`, `add_path`, `sent`, `inbound_from`, and
  `endpoint_events_only`. The crate-private `transmit` returns the path's
  local handle beside each `Transmit`, which the simulator routes by and
  the public `poll_transmit` drops, so `Transmit` keeps its shape: it is
  exhaustive with only public fields and kuic is on crates.io, so any new
  field is a break Nightly's `api-diff --deny` refuses in the additive
  phase (failover and the public API adds it as one breaking change, in
  the cycle's breaking phase).
- The config accepts a path limit over one, and `just rs kuic-many` runs
  with `KUIC_TEST_MAX_PATHS=4`; a test that counts frames the extra
  connection IDs change opts out where it says why. Bench `*_negotiated`
  rows at a limit of four join those at one.
- `rs/kuic/README.md`: the Multipath section's bounds, and Carried changes
  entries for what abandoning a path does to loss recovery and for
  `max_pto`, so a quinn sync knows which upstream fixes need adapting by
  hand.
- What [the many-path route](https://github.com/moq-dev/moq/pull/11208)
  left for this piece, since path 0 alone never runs it: `PathFrames` and
  `PathState::take_sent`, which carry the multipath frames a packet held
  back to the queue when it is lost; `NumberSpaces::{get_mut, iter}`;
  `Multipath`'s retired path IDs with `unretired` and its
  `unretired_skips_retired_ranges` test; `PathMap::{insert, remove}` out of
  `#[cfg(test)]`; `ManyState`'s data path, pending frames, remote statuses,
  and reset tokens, and `ManyPath`'s lifecycle and `heard`, where its
  `PathState` impl now copies the one-path route's; and `OnlyPath`'s
  `Default`, `Ord`, and `Display` where the many-path route's generic code
  needs them.
- What holds on the many-path route only while path 0 is the only path,
  which the bug-hunt reviews of
  [the many-path route](https://github.com/moq-dev/moq/pull/11208) named:
  - `path_named` and `received_path_abandon` (with its `debug_assert_eq!`)
    take every path ID within the limit for an open path and index the
    `PathMap` with it. A frame naming a path this end can no longer
    process, such as an abandoned one, is ignored (RFC 10069 section 4),
    while PATH_NEW_CONNECTION_ID and PATH_RETIRE_CONNECTION_ID for a path
    ID within the limit that is not open yet keep or retire that ID's
    connection IDs, which opening it needs (the connection ID per unopened
    path below).
  - `transmit_on`'s `finish_first`, and `space_can_send` on every
    transmit, index the sending path's Handshake space on the strength of
    the Handshake keys alone, which a client that opens a second path
    before HANDSHAKE_DONE breaks (index path 0, or `spaces.get`).
  - `is_probing_packet` counts NEW_CONNECTION_ID, and so
    PATH_NEW_CONNECTION_ID, as a probing frame, which path validation on
    another path should revisit.

Until failover ranks paths, the many-path route keeps data on the current
path while it is open and otherwise moves it to the lowest open path. A
`#[cfg(test)]` helper sets the data path, which that rule then keeps, so
this piece's tests can carry data on path 1 while path 0 stays open, where
the reference marks path 0 a backup; failover and the public API moves
them to PATH_STATUS and deletes the helper. Drop each `#[allow(dead_code)]`
in `frame.rs` whose item this piece first uses.

Decided 2026-12-01 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7316735826)):
✅ a client may open a path once the handshake completes and sends nothing
on it until the handshake is confirmed, with no new API, kept for
simplicity (rejected: waiting for confirmation behind a public
`poll_confirmed`; waiting behind `OpenError::Unconfirmed` and a retry). A
more exact gate, starting a path's timers when it can first send, is the
follow-up the maintainer asked for; this piece's PR files it as the quest
guide's Follow-ups say (the reference drafted it as
`quest/m4/quic-multipath-open-gate.md`).

Also from the reference's review, open to review:

- **One connection ID per unopened path**, topped up to the usual count
  when the path opens (RFC 10069 section 3.2.1). Issuing the whole
  `active_connection_id_limit` per path was where the prototype's
  negotiated handshake cost went.
- Connection IDs for every path come from the endpoint's one generator, so
  each carries the worker steering byte or QUIC-LB server ID that routes a
  packet from a new address to the connection's owner.
- Each extra path registers its own reset token at its own address when it
  opens, as the maintainer asked on PR 9897 on 2026-11-30 (a token was
  registered under path 0's address for other paths). Keep `main`'s
  `replace_path`, which does not register the token again on migration:
  the reference does, which would announce it at every new, even
  unvalidated, address, and connection IDs per path kept `main`'s on that
  ground. If a test shows migration needs it, ask, since it changes the
  one-path route.
- A path's lifecycle is one enum whose variants carry their data
  (validating, live, abandoned with its reason), per `REVIEW.md`.
- A path is abandoned after its own idle timeout, and only a packet
  received on the path resets its idle deadline, so a path whose probes go
  unanswered is still abandoned.
- Each transmit names the path's local end with an opaque handle the
  driver maps to a socket and an interface (beside the `Transmit` here,
  on it once public): Linux can pick the interface per
  packet on one socket, while Android binds a socket per network, so the
  core must assume neither.
- Bound what a peer can make this end hold by the local path limit:
  paths, path IDs given up, connection IDs per path, queued retirements,
  per-path recovery state, and the freed paths waiting to be reported
  (capped at the limit, dropping the oldest, as the reference does) scale
  with it and with nothing the peer sends. A path ID returns only once the peer has heard this end's
  PATH_ABANDON, so a peer that ignores those cannot spend IDs faster than it
  hears them.

Never lift the reference's own per-path nonce, including `tests/util.rs`
wrapping its test providers in `moq_crypto::provider::per_path`: per-path
keys come from rind-rustls
([moq-dev/moq#10551](https://github.com/moq-dev/moq/pull/10551)). Keep out
the rest of the hot-path splits the many-path route lists.

Verify:

- The whole kuic suite, plain and through `just rs kuic-many` at four
  paths; every drill mutation still trips; `one_path_layout` holds; and
  `just test interop --all`, which shows the unnegotiated wire unchanged.
- `just bench-kuic count`: no counted row more than 1% over the merge-base
  with multipath off, and the `*_negotiated` rows at limits of one and four
  within the budget the maintainer set on the many-path route's PR (8% per
  packet and 8% per handshake at a limit of one path, decided 2026-12-09;
  rejected: 6% per packet and per handshake), which `bench/kuic.py` checks
  against each row's paired one-path row at the head instead of the
  merge-base bound (the many-path route). This PR is the first to count a
  limit of four, so it proposes that handshake figure from its counts for
  the maintainer to
  set, as the many-path route's PR does the rest (measure first, decided
  2026-12-09), and writes it into `rs/kuic/README.md`.
- Its own tests, on the seeded sim with mocked time and bufferbloat-shaped
  links, reading path events and per-path stats where the reference does: a
  second path opens and validates at both ends while path 0 carries the
  data; one connection ID per unopened path; a packet that fails to
  authenticate opens no path; a peer past the path limit is refused; a
  failed validation abandons only that path; an abandoned path's state is
  freed, what it had in flight arrives over another path, and its late
  packets are dropped, path 0's included; path IDs return once the reply is
  heard; both ends abandoning at once; the peer abandoning the last path
  closes; abandoning after a close is refused; a path opened before the
  handshake is confirmed or before its connection ID arrives; multipath
  frames sent to a spurious address sent again (with a frame this piece
  sends, where the reference uses PATH_STATUS); reordering raising only its
  own path's packet threshold; no path to the handshake address without
  migration; a silent path idles out while a validating one waits; a quiet
  path's keep-alive timer not firing again for each packet another path
  receives; reset tokens follow their path; connection ID rotation, a
  retirement burst across many path IDs, a PATH_CIDS_BLOCKED or
  PATH_RETIRE_CONNECTION_ID past what was issued refused, and a gone path's
  lost connection IDs and tokens sending nothing; a key update on another
  path while the old keys are kept; an early HANDSHAKE_DONE leaving no
  Initial keys once other paths exist; and rebinding on a second path.
- A second way: a property test over random schedules of opens, abandons,
  and reordering (the reference's `mod schedules` without its cuts and
  statuses) checks that every stream arrives once and in order, the
  connection never deadlocks, and neither end holds more paths or
  connection IDs than its limit; the connection fuzz target negotiates a
  limit of three paths and gains the reference's `OpenPath` and
  `AbandonPath` ops (with its crash input, if it replays here); and an
  in-process check against a pinned noq-proto validates a second path at
  both ends, in both roles (scratch, recorded under the PR's Validation).

The outside review is a security review: accepting a path only after a
packet on it decrypts, anti-amplification on a new path, the bounds above,
abandoned paths' ACKs and resends, and key updates across paths.

Public API: additive, as PR 9897 settled: the four abandon codes on
`TransportErrorCode` and `From<TransportErrorCode> for VarInt`, and
`Stats::path`'s doc. `Transmit` is unchanged. Wire: RFC 10069's path frames on a negotiated connection, which
only kuic's tests and benches can negotiate.

## Hosts

- linux - acceptance counts instructions under Valgrind
