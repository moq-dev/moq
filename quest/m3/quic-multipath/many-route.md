# [L] kuic moves a negotiated connection onto the many-path route

## Goal

Two kuic endpoints that each set a path limit negotiate
[RFC 10069](https://www.rfc-editor.org/rfc/rfc10069), and the connection
moves to the many-path route (`Conn<Many>`) at authenticated handshake
completion on both sides, then runs there on path 0. A connection that
moves sends the same bytes as one built on the many-path route, and the
whole kuic suite passes a second time with both ends setting a limit of one
path. A connection that did not negotiate multipath sends the same bytes as
today and runs the one-path route with no multipath layout, within
[the kuic performance rule](/rs/kuic/AGENTS.md) against this piece's
merge-base, measured with `Conn<Many>` compiled into every counted bench
binary that runs connection code. The path limit stays crate-private, set only by kuic's tests and,
through the `fuzz` feature, its benches; the one public addition is
`ConfigError::Multipath`, which PR 9897 settled.

## Plan

Decided 2026-12-09 (maintainer, through the coordinator session, on
[moq-dev/moq#11206](https://github.com/moq-dev/moq/pull/11206#issuecomment-7544188757)): ✅ the
multipath protocol lands as three pieces, one after another, each [L]: this
one, then [the path lifecycle](/quest/m3/quic-multipath/path-lifecycle.md),
then [failover and the public API](/quest/m3/quic-multipath/failover-and-api.md)
(rejected: two pieces, the second about 4.1k lines; one XL piece of about
5.9k lines; four or five pieces, since opening and abandoning a path share
every invariant and splitting them forces throwaway stubs). Each is rebuilt
fresh from `main` on its own quest branch with
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)'s head
`540565525` as the reference, not cherry-picked (rejected: reusing PR 9897
for the last piece). This piece carries the route's mechanics and its
performance risk, so its 1% check shows what a second compiled copy costs
the one-path route before any path logic lands.

Decided 2026-12-09 (same session): ✅ a `#[cfg(feature = "fuzz")]` setter
for the path limit, which the benches use, so `just bench-kuic count`
measures `Conn<Many>`'s real cost to `Conn<One>` from this piece. With the
limit set only under `cfg(test)`, fat LTO proves it unset in the bench
builds and deletes `Conn<Many>`. Failover and the public API deletes the
setter when `max_paths` turns public (rejected: first measuring the real
cost in the last piece).

The [epic](/quest/m3/quic-multipath/README.md) records the decisions this
builds, with what each rejected: one source compiled per route, with what
only several paths need behind the route type; a negotiated connection runs
the many-path route with one path or several, on a budget of its own; the
route taken at authenticated handshake completion on both sides, never on
the server's first packet; and no cargo feature. It follows the epic's
recommendations too: RFC 10069's final codepoints only, and noq-proto's
design ported by hand.

Lift from `540565525` only the many-path hooks. Everything the earlier
pieces rebuilt stays `main`'s: the frames and transport parameter, the
crate-private `path::Id`, packet protection taking a path, the endpoint's
per-path maps and boxed `ConnectionEventInner::Other`, the stack
`ResetToken`, the client's Initial-key discard on HANDSHAKE_DONE, the
real-TLS rows, and the per-path state on the one-path route. Never lift
the reference's own per-path nonce (`rs/moq-crypto/src/multipath.rs`,
`moq_crypto::provider::per_path`, and `tests/util.rs` wrapping its test
providers): kuic calls rustls's standard per-path methods, which
rind-rustls implements
([moq-dev/moq#10551](https://github.com/moq-dev/moq/pull/10551)).

- `route.rs`: `Many`, `Route::{many, many_ref}`, `PathMap<T>`'s `Paths`
  impl and the `Paths` methods it needs, and `OnlyPath`'s `Default`, `Ord`,
  and `Display` where the many-path route uses them.
- `paths.rs`: `PathMap<T>` with its `path_map_keeps_id_order` test,
  `PathState::take_sent`, and `PacketNumberFilter` moved from `Conn` onto
  `Path<R>`, where [number spaces](https://github.com/moq-dev/moq/pull/11158)
  left it.
- `spaces.rs`: `Spaces` with the handshake pair boxed on path 0 and
  `from_one`, `PathFrames`, and `NumberSpaces::{get_mut, iter}`.
- `forward.rs`: `Inner::Many(Box<Conn<Many>>)`, the cold `many`
  trampoline, `replace_inner` (each `unsafe` with its safety argument),
  `promote`, and `handle_event`'s dispatch.
- `connection/mod.rs`: `Step`, `Promote`, `resume`, `replay_early_1rtt`,
  the mid-datagram deduction of `udp_rx.bytes` and `total_recvd` so the
  promoting datagram counts once, `multipath_frames`,
  `negotiated_multipath`, `path_named`, and `multipath_conn`.
- `multipath.rs`: `ManyState`, `ManyPath` and its `PathState` impl,
  `Multipath` with its `unretired` test, `into_many`, and
  `start_multipath`, holding only what path 0 needs.
- Negotiation: the crate-private `transport::Config::max_paths:
  Option<NonZeroU8>` with the test-only `many_route` and
  `KUIC_TEST_MAX_PATHS`; `ConfigError::Multipath`, a new variant of the
  public, `#[non_exhaustive]` `ConfigError`; the server endpoint config's
  `multipath()` and non-empty connection ID checks; `Endpoint::connect`'s
  path limit check; `start_accept` clearing `initial_max_path_id` for an
  empty source connection ID, which RFC 10069 section 2.1 has the client
  refuse; `TransportParameters::new` setting `initial_max_path_id`; and
  `handle_peer_params` refusing an empty source connection ID. A peer
  without the extension ignores the parameter and the connection stays on
  the one-path route.
- Advertise multipath only when the crypto config's `multipath()` answers
  true, since sealing on another path panics on a refusal. Ask it where the
  config is checked and only when a path limit is set, so
  `configs_probe_once_off_the_handshake` keeps holding, and drop its
  `expect(dead_code)`.
- `rs/justfile`'s `kuic-many` and `sh/rs/select.sh`: the kuic suite runs
  again with `KUIC_TEST_MAX_PATHS=1`, so every single-path test also runs
  the many-path route. A test that cannot says why where it opts out (a
  one-path config): those that give a client receive timestamps
  (`tests/receive_ts.rs`, `tests/realtime.rs`, `tests/scream.rs`,
  `tests/probe.rs`, and the like), which the guard below refuses, and those with zero-length
  connection IDs, which multipath refuses.
- Benches: `Setup::negotiated` and `*_negotiated` rows at a limit of one
  path on swole's harness (`main` moved the benches to it after
  `540565525`), in every counted target that runs connection code. The
  benches are their own crate, so the `fuzz` feature carries both halves:
  the setter for the path limit and a getter beside `kuic::fuzz`'s
  `is_handshaking`, with which `Pair` asserts that each negotiated row's
  connections reached `Conn<Many>`, as the reference does through the
  public `max_paths`. Both are `#[doc(hidden)]`, which cargo-semver-checks
  leaves out of the public API: `fuzz` is a public feature, so deleting
  them would otherwise be a break Nightly's `api-diff --deny` refuses
  if a cut published them first.
- The connection fuzz target negotiates a limit of one path, except its
  extensions variant: there the client keeps receive timestamps and no
  path limit, and the server sets both, so a multipath relay's `Conn<One>`
  connections stay fuzzed with timestamps. `Peer::taint`
  (`fuzz/connection.rs`) decodes with multipath enabled wherever its
  connections negotiated it: it calls `frame::Iter::new(.., false)` today,
  which stops at the first RFC 10069 frame, so a forged STREAM or DATAGRAM
  behind one would go untainted.
- `bench/kuic.py`: `rows()` holds every row both sides have to
  `ROW_BOUND`, 1% over the merge-base, and knows nothing of negotiated
  rows. Teach it to pair each `*_negotiated` row with the one-path row of
  the same workload at the head, exempt it from the merge-base bound, and
  report its ratio while the budget is undecided (this piece). Once the
  maintainer sets the budget, it sits beside `ROW_BOUND`, and the count
  fails a negotiated row over it, from the path lifecycle on. Otherwise,
  once this piece lands, the path lifecycle's and failover's count would
  hold these rows to 1% over this piece and fail on the work they add on
  purpose. Cover it in `bench/kuic.test.py`, and say so in
  `bench/README.md`'s kuic section.
- `rs/kuic/README.md`: a Multipath section crediting noq-proto (moq-dev/noq,
  the same quinn lineage and licenses) and describing the route change and
  `just rs kuic-many`, and the Routes section, which still calls
  `Conn<One>` the only route.

This piece allows a path limit of one: an `initial_max_path_id` of 0, under
which RFC 10069 section 2.1 makes a frame naming any path but 0 a
PROTOCOL_VIOLATION. The config refuses a larger limit until the path
lifecycle lands, since this end could not serve the paths it would
advertise. On the many-path route, each RFC 10069 frame gets only the arm
path 0 needs, and `frame_path` refuses one naming a path above the limit
with PROTOCOL_VIOLATION: PATH_ACK and the PATH_ forms of the connection ID
frames naming path 0 are processed as their RFC 9000 forms;
`received_max_path_id` refuses a MAX_PATH_ID below the peer's initial
limit (RFC 10069 section 4.6) and records the raised one, for which this
end has no path to issue; PATHS_BLOCKED is recorded;
`received_path_cids_blocked` refuses a PATH_CIDS_BLOCKED for path 0 whose
Next Sequence Number is above the next one this end would issue (section
4.7; the reference compares it with `issued`, a count, so the next
sequence itself is accepted); PATH_STATUS for path 0 is
accepted and otherwise ignored until failover uses it; and a PATH_ABANDON
of path 0, the only path, closes with NO_VIABLE_PATH. Path 0 keeps sending
ACK and the RFC 9000 connection ID frames, as `main` does, so a moved
connection's bytes match. Path IDs convert at each boundary, so none
aliases path 0. Drop each `#[allow(dead_code)]` in `frame.rs`
whose item this piece first uses, and point the rest's reasons, which name
the deleted `core.md`, at the piece that first uses them.

RFC 10069 section 4 refuses a multipath frame in any packet but 1-RTT,
which [moq-dev/moq#10451](https://github.com/moq-dev/moq/pull/10451) asked
the protocol to check after the route change. kuic drops 0-RTT before
decryption (`PacketDecodeError::ZeroRtt`), so the guard is a test: a 0-RTT
packet carrying a multipath frame, alone and coalesced ahead of a 1-RTT
packet, after the route change, never reaches `process_payload`. If any
path admits one, refuse it with PROTOCOL_VIOLATION.

**No silent `receive_timestamps` mismatch** (decided 2026-12-08,
maintainer, `/quest-plan`): ✅ fail loud in `kuic::client::Config`
validation when a client sets both a path limit and `receive_timestamps`
(`Endpoint::connect`, where a client's config is checked, since
`client::Config` has no validation of its own),
since ClientHello sends both parameters before it knows whether the server
accepts multipath, while `kuic::server::Config` may set both, so a
multipath relay keeps receive timestamps on every `Conn<One>` connection.
`rustls::quic::ServerConnection::new` serializes the server's transport
parameters before it parses ClientHello, so such a server still advertises
`max_receive_timestamps_per_ack` on a multipath handshake. To stay
wire-compatible across rolling upgrades once newer clients ship
[PATH_ACK_RECEIVE_TIMESTAMPS](/quest/0.24/quic-multipath-receive-ts.md),
decode PATH_ACK_RECEIVE_TIMESTAMPS on `Conn<Many>`, processing its per-path
ACK ranges and discarding the timestamp deltas until that quest consumes
them, and drop `receive_timestamps::Log` on both sides at promotion, so
neither emits timestamps on `Conn<Many>` until that quest adds per-path
emission (rejected: failing loud on server endpoint configs, which breaks
receive timestamps on a multipath relay's one-path connections; letting a
client combine both silently). The client's refusal is
`ConfigError::Multipath`, its message naming receive timestamps too,
rather than a variant of its own that
[PATH_ACK_RECEIVE_TIMESTAMPS](/quest/0.24/quic-multipath-receive-ts.md)
would leave unused. The decoder keeps `main`'s unboxed
`Frame::PathAck(PathAck)` and frame-owned `size_bound()`: `PathAck`, which
says today that it never carries receive timestamps, records which type it
was (a flag fits `Frame`'s 112 B), so `PathAck::ty` reports
PATH_ACK_RECEIVE_TIMESTAMPS and `process_payload` refuses one with
PROTOCOL_VIOLATION when this end set no `receive_timestamps`, as `main`
refuses an unsolicited ACK_RECEIVE_TIMESTAMPS. It is decoded only where the
RFC 10069 types are, joins both of `fuzz.rs`'s lists of frame types
(`MULTIPATH_FRAME_TYPES`, the types the differential `frame` target
expects decoding without multipath to refuse, and `frame_types()`, which
`seeds_reach_every_frame` holds to a decoding seed each),
and keeps
`just rs frame-drop` passing: each variant that needs dropping is moved out
in an arm of its own
([moq-dev/moq#10790](https://github.com/moq-dev/moq/pull/10790)).

Decided 2026-12-09 (maintainer, through the coordinator session, on
[moq-dev/moq#11206](https://github.com/moq-dev/moq/pull/11206#issuecomment-7545111497)): ✅ this piece decodes
PATH_ACK_RECEIVE_TIMESTAMPS, at the codepoints section 5 of
draft-ietf-quic-receive-ts-03 gives it (0x03178309, and 0x0317830a with ECN
counts; draft-04 keeps both), refused with PROTOCOL_VIOLATION when this end
asked for no timestamps (rejected: a separate small PR ahead of this
piece).

Decided 2026-12-09 (same comment): ✅ the negotiated connection's budget is
measured first (rejected: adopting PR 9897's budget now; tightening it
now). It stays undecided until this piece counts the `*_negotiated` rows:
its PR then proposes a budget from those counts, against the same commit's
one-path rows as `bench/kuic.py` pairs them (above), as a `Maintainer:`
decision for the maintainer to set, and writes the figure set into
`rs/kuic/README.md` and beside `ROW_BOUND`. PR 9897's 2026-12-01
figures
([the comment](https://github.com/moq-dev/moq/pull/9897#issuecomment-7310555806):
at most 8% more instructions per packet at either path limit, and per
handshake 8% more at a limit of one and 35% at four) are the starting
proposal, not settled. This piece counts only a limit of one, so the
limit-four handshake figure is proposed the same way by the path
lifecycle's PR, the first to count those rows.

Keep `main`'s `sent_with_keys` counting, which number spaces preserved:
every packet number allocated counts toward the key phase, a skipped one
included, through `PacketBuilder::new`'s `next_packet_number` delta, now
read from the path's packet number filter. `540565525` counts once per
packet built, which fires the routine key update one packet later for each
number skipped in the phase.

Of the reference's hot-path splits, `main` kept only those a one-path count
needed ([moq-dev/moq#10452](https://github.com/moq-dev/moq/pull/10452)).
Leave out the rest, each of which counted under 0.1% a row without the
many-path route: qlog's three guards, the PATH_RESPONSE pops (keep `main`'s
`pop_off_path` and `pop_on_path`), the ACK_FREQUENCY ack search, packet
number skips, the sent history's cold eviction, the out-of-line DATAGRAM
writer, `#[inline(never)]` on `populate_packet` and on the credit accrual,
`pto_count` as `u16`, and the `#[inline]` hints on `can_send`,
`packet_received`, `unprotect_header`, `MtuDiscovery::on_acked`, and the
frame writers. Leave out too the reshapes number spaces declined (the probe
loop's `loss_probes_due` precheck, `get_mut` in `on_packet_authenticated`,
and deferring `on_ack_frequency_update` in `populate_packet`, which the
path lifecycle restores for its fan-out to every path). Re-add one only
where a count shows a route needs it. The same holds for the per-path
packet protection calls, which
[moq-dev/moq#10551](https://github.com/moq-dev/moq/pull/10551) kept out of
line: split them only if a negotiated count shows the call matters.

**The second compiled copy is not free, and this piece is where it
arrives.**

- Each helper the send and receive paths call once gets a second caller,
  and LLVM stops inlining it: the prototype's one-path route came out 0.5
  to 0.8 points worse before anything was done about it. Move the
  route-only state first, then count, and force inline only what a count
  still names, each attribute saying in a comment which row needs it. None
  may move a row of a bench that runs no connection code: the prototype's
  attributes moved `schedule` rows by -23% to +10% and `sent_packets` rows
  by 3% to 5%, and it ended with two function bodies duplicated to hide
  that. If the 1% check fails, optimize here before landing.
- Watch forced inlining and `.text` growth even when the counts drop: the
  prototype's 36 forced helpers took 28% to 30% more instruction-cache
  refills per instruction on the receive and send rows and grew the
  `receive` bench's `.text` by 562 KB (15%).
- `connection_blocked` and the 64-byte write rows are where the public
  forwards show: 1% to 2.3% for the second route in the prototype.
- ✅ `Conn<One>` stays inline in `Connection`, measured beside a boxed
  `Many` (rejected: boxing `One`, as the seam's plan sketched; decided on
  [moq-dev/moq#10049](https://github.com/moq-dev/moq/pull/10049#issuecomment-7297240401)).
  With one route, `Box<Conn<One>>` cut the handshake 2.95% but put seven
  rows over 1%, each in glibc's allocator: `endpoint_route` at 256
  connections 9.6%, and `connection_blocked` at churn 16 3.3%. Count the
  boxed `Many` against an inline one too, on both routes' rows.
- Hardware counters, instruction-cache refills, and the relay over QUIC
  (`just bench-relay <base> quic`, whose instruction footprint is many
  times a kuic bench's, so a larger hot path costs cycles there first) run
  before release and in the planned nightly series, not per PR. Run on
  demand with `just bench-kuic compare`, attribute each hardware row
  against A/A copies of each side before tuning it: copies of one binary
  differed by up to 9% on the seam
  ([the finding](https://github.com/moq-dev/moq/pull/10021#issuecomment-7297240993)).
  If such a run shows the one-path route's cycles moved by the second copy
  while its instructions did not, as PR 9897's head did (receive about
  +2.3%, handshake +4.6%), the maintainer already settled it on
  [2026-12-01](https://github.com/moq-dev/moq/pull/9897#issuecomment-7310555806):
  land, and plan a code layout follow-up (a linker symbol order or PGO;
  the reference drafted `quest/m3/quic-multipath/layout.md`).
- The prototype is a reference for what was tried, not a base: local
  branch `proto/quic-ext/route` at `62f4baf0d` in the maintainer's
  checkout, never merged.

Verify:

- The whole kuic suite, plain and through `just rs kuic-many`; every drill
  mutation (`test/drill/sensitivity.sh`) still applies with
  `patch --fuzz=0` and trips; `one_path_layout` holds with no multipath
  field on the one-path route; `just rs frame-drop`; and
  `just test interop --all` (the repository's rule for wire changes; no
  built binary can negotiate multipath yet, so it shows the unnegotiated
  wire unchanged).
- `just bench-kuic count`: no counted row more than 1% over the merge-base
  with multipath off and with it advertised by one end only (the same
  route), the `endpoint_tls/*` rows included. Confirm that each counted
  bench binary that runs connection code holds `Conn<Many>`'s symbols,
  so fat LTO kept it. The `*_negotiated` rows report their ratio to their
  paired one-path rows at the head, from which this piece proposes the
  budget (above), and stay out of the merge-base bound.
- Its own tests: the route change at authenticated handshake completion,
  with the Finished reordered behind 1-RTT packets, a close queued while
  the Finished is outstanding, and a Retry; a connection that moves sends
  what one built on the many-path route sends, byte for byte; negotiation
  only when both ends opt in; a frame naming path 1 refused under a limit
  of one, and a MAX_PATH_ID below the initial limit and a PATH_CIDS_BLOCKED
  past what was issued refused; the one-path route refusing multipath
  frames; no discarded
  handshake spaces kept after the move; the promoting datagram counted
  once; a server advertising no path limit to a client with zero-length
  connection IDs; a provider whose `multipath()` answers false advertising
  nothing; the client config refusing a path limit with receive
  timestamps; a server keeping receive timestamps on `Conn<One>` while
  dropping its log on `Conn<Many>`; a PATH_ACK_RECEIVE_TIMESTAMPS whose
  ranges acknowledge and whose deltas are dropped, and one refused when
  this end asked for no timestamps; each negotiated bench row's
  connections on `Conn<Many>`; and the 0-RTT case above.
- A second way: the connection fuzz target (above) negotiates a limit of
  one path, so promotion and the many-path route take its injected and
  reordered packets, and an in-process check against a pinned noq-proto negotiates
  multipath in both roles (scratch, recorded under the PR's Validation).

The outside review covers `replace_inner`'s `unsafe`, promotion in the
middle of a datagram, the receive timestamps handling, and the 1% count.

Public API: additive, `ConfigError::Multipath` (as PR 9897 settled it);
the path limit's setter and getter under the `fuzz` feature are
`#[doc(hidden)]`, and the last piece deletes them. Wire: RFC 10069 negotiation and the frames path 0 needs,
reachable only from kuic's tests and benches, plus PATH_ACK_RECEIVE_TIMESTAMPS
decoding on a negotiated connection; a connection that did not negotiate
sends the same bytes.

## Hosts

- linux - acceptance counts instructions under Valgrind

## Related

- [An established idle QUIC connection drops what it no longer needs](/quest/m3/idle-conn-memory/quic-state.md) - boxes the Initial and Handshake spaces behind a `Spaces` type, the seam this puts the many-path route's spaces behind; neither requires the other, so the second to land builds on the first
- [Receive timestamps over multipath (PATH_ACK_RECEIVE_TIMESTAMPS)](/quest/0.24/quic-multipath-receive-ts.md) - lifts the client guard and the log drop this adds, once per-path timestamps ship
