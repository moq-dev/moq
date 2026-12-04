# [S] Finalize moq-lite-07

## Goal

When the maintainer says to cut it, moq-lite-07 becomes a published version:
it negotiates as `moq-lite-07`, the `moq-lite-07-wip` identifier is gone, its
draft revision describes the wire as it stands, and the next cut of `main`
into `release` ships it in Rust and JS. A deployment pinned to `release` can
then roll lite-07 out without a wip wire changing under it.

## Plan

Decided 2026-10-05 by the maintainer: finalizing lite-07 is upstream work
with its own quest. Until now nothing upstream owned it, while downstream
rollouts waited on it and the
[mesh condition](/quest/m5/lite07-mesh.md) here waited on moq.pro. This quest
waits on nothing outside the repository; the rollouts and the mesh condition
follow it.

Freeze policy, decided by the maintainer 2026-10-05: "just keep adding stuff
to lite-07 until I say to cut it. quests should target the -wip release."
Every wire quest targets the current wip version, and lite-07 keeps growing
until the maintainer calls the cut. This quest is the mechanical rename and
checks done at that call; the Required list is the work already known to land
first, not a closed freeze set.

A route layer lands in lite-07, decided 2026-10-05 and redesigned 2026-11-15
(below). As shipped by [moq-dev/moq#8987](https://github.com/moq-dev/moq/pull/8987),
relays exchange ROUTE, ROUTE_END, DEAD, and DRAIN, every claim belongs to the
relay that announces it, and the native hop list is gone, with
`Path Base`/`Path Keep` compression in place of `Hop Base`/`Hop Keep`; a claim
from a lite-06 peer or across a scoped grant carries a chain instead, and
moq.pro's lite-07 rollout plans for that wire
([lite07-mesh](/quest/m5/lite07-mesh.md)). Only
Routes and announces (finished in [moq-dev/moq#9202](https://github.com/moq-dev/moq/pull/9202)) gated the cut,
not the later federation/P2P integrations. Decided 2026-10-13: routes now
owns the tier/partition correctness tests, so they run before the cut.
Reaffirmed 2026-11-14 (maintainer, the m2 triage, below). Peer
grants and metadata-only subscriptions do not gate it: neither is clustering
stability. Both are additive and, per the freeze policy, target whichever lite
wip is current when they land (superseded 2026-11-26 for metadata-only
subscriptions, which now gate lite-07; see below). Decided 2026-10-25: no routing identity proof
gates the cut, and lite-07 routing identities stay declared and unverified
(2026-11-02: peer grants are dropped and no key proof is planned). Reversed
2026-11-04 (maintainer, /quest-unblock): a peer proves a route key before the
cut, which landed as lite-07's Route Key Setup Parameter. Reversed again
2026-11-15 by the redesign below, which removed the parameter in
[moq-dev/moq#8987](https://github.com/moq-dev/moq/pull/8987). Decided 2026-10-26
(maintainer): receivers do not stamp per-session identities either, since
that splits one origin into several identities across a relay mesh.

Decided 2026-10-08: Restart and AUTH join Required, since both change the
lite-07 wire. Compressed tracks joined on 2026-10-17 and landed
([#5928](https://github.com/moq-dev/moq/pull/5928),
[#6228](https://github.com/moq-dev/moq/pull/6228),
[#6230](https://github.com/moq-dev/moq/pull/6230)). SUBSCRIBE_OK carrying live media time was dropped: no reader
was named, and `set_live` covers it.

The cut:

- Every quest under Required has landed.
- No warm field is on main or in an open PR against lite-07-wip:
  [the warmth port](/quest/m3/cache-routing/select.md) waits until after the
  cut (maintainer, 2026-11-20).
- The identifier becomes `moq-lite-07` in `rs/moq-net` and `js/net`, in the
  draft (whose text already names the rename), and at every site spelling
  the wip ALPN: grep the repository for `moq-lite-07-wip`. A wip peer and a
  final peer refuse each other by ALPN rather than misparse; no
  compatibility shim.
- The draft's lite-07 changelog matches the wire and `just drafts check`
  passes.
- SETUP keeps its stronger rule: #4820 put it under the general Message
  Length cap, which only permits rejection (MAY), while "a receiver MUST
  treat a longer SETUP as a protocol violation" stays. The lite-07 changelog
  names that rejection, not only the cap.

Decided 2026-10-20 (maintainer): the drop set joined Required, because it
changes lite-07's SUBSCRIBE_DROP. That wire work, SUBSCRIBE_SKIP and the
`Update` number on SUBSCRIBE, SUBSCRIBE_UPDATE, and SUBSCRIBE_DROP, landed in
[moq-dev/moq#7670](https://github.com/moq-dev/moq/pull/7670); what remains of
the drop set is memory accounting with no wire change, so it no longer gates
the cut. Nothing
else from the auth line gates the cut: its lite-07 wire work, the SETUP Token
parameter, has landed, and the rest is API work that does not block the rename.

The archive line's TRACKS request (a per-broadcast track listing that
replaced SUBSCRIBE_ALL) landed in [#6158](https://github.com/moq-dev/moq/pull/6158)
and [#6167](https://github.com/moq-dev/moq/pull/6167), and the padding stream
type for the browser [padding probes](/quest/m5/probe-padding.md) landed in
[#6233](https://github.com/moq-dev/moq/pull/6233).
Decided 2026-10-30 (maintainer, on
[moq-dev/moq#7390](https://github.com/moq-dev/moq/pull/7390)): those probes
pad with datagrams rather than streams, and padding datagrams are supported
only on lite-07. Lite-07 now defines the padding datagram type and both receivers
discard it.
The `Time(pts)` range end rides in the subscribe-ranges children already Required.

Decided 2026-10-27 (maintainer): of Subscribe ranges,
only the children that change the lite-07 wire gate the cut:
Lite-07 ranges ([moq-dev/moq#7872](https://github.com/moq-dev/moq/pull/7872)),
JS ranges ([moq-dev/moq#7696](https://github.com/moq-dev/moq/pull/7696)), and
Lite-07 FETCH is single-group only ([moq-dev/moq#8616](https://github.com/moq-dev/moq/pull/8616)). The
fill path, fetch as a range, and the start bookkeeping change no wire.

Decided 2026-10-25 (maintainer): addressing groups by timestamp gates the
cut, since it removes group sequence numbers from the lite-07 wire.

Rust's lite-07 varints already carry the full 64 bits the draft specifies,
so no codec work waits on the cut.

Decided 2026-10-13: servers accept finalized lite-07 by default, and
first-party Rust and JS clients prefer it with older-version fallback. Test
the negotiated version against new and old servers and refusal of the wip
identifier. This release adopts the new routing contract end to end.

Public API: the lite-07 version constant and ALPN lose `-wip`. Wire: lite-07
is published; older versions are unchanged.

Timestamp provenance landed in
[#6150](https://github.com/moq-dev/moq/pull/6150), and the 2^61 - 1
timestamp bound in [#6168](https://github.com/moq-dev/moq/pull/6168).

Decided 2026-11-07 (maintainer, /quest-plan from the API sweep of open PRs and remaining quests): Required names every quest that may still change lite-07 bytes.
One exception, decided 2026-11-19 (maintainer, in the coordinating session):
[the warmth port](/quest/m3/cache-routing/select.md) may add bytes to
lite-07 and is not under Required, because the cut does not wait for it. The
cut is made once every Required quest has landed, and the port is judged
then, by the cut step above: its wire is in lite-07 if the port has landed
and passed the mesh replay by that moment, and otherwise moves to the next
wip version. A port that lands in the days between the last Required quest
and the cut is in, on the same test.
Superseded 2026-11-20 (maintainer, in the coordinating session): the port
waits until after the cut, behind latency link costs on the deployment, so
lite-07 freezes without a warm wire.
The explicit `Oldest` anchor rides [time addressing's model](https://github.com/moq-dev/moq/blob/7d1bee79cb8fcb4d816fc53f0547ef8b2b19756a/quest/m2/time-addressing/model.md),
whose lite-07 encoding [lite-07 by start](https://github.com/moq-dev/moq/pull/8908) carries.

Decided 2026-11-10 (maintainer, /quest-plan on what could be proved about
moq-net): ✅ the cut waits for the symbolic model of the Route Key Parameter
(rejected: neither proof gating, as the TLA+ models do not; the inductive
routing invariant gating too, which sits behind the mesh model). The signed
transcript freezes at the cut and a flaw in it can only be fixed on the wire.
Ended 2026-11-15 with the Route Key (below).

Decided 2026-11-14 (the m2 triage before the cut, under /quest-afk; the
maintainer picked these on
[moq-dev/moq#8768](https://github.com/moq-dev/moq/pull/8768)), applying the maintainer's rule that m2 keeps only what
would need a breaking release had it landed right after the cut:

- ✅ [The request loop](https://github.com/moq-dev/moq/pull/8881) moved
  to m3 and no longer gates this: a fixture and a fix with no wire change.
  It returned to m2 on 2026-11-15 and still does not gate this.
- ✅ Route layer acceptance stays
  in Routes and announces, so this
  waited on it until [moq-dev/moq#9202](https://github.com/moq-dev/moq/pull/9202) finished both (maintainer, /quest-complete on
  [moq-dev/moq#8768](https://github.com/moq-dev/moq/pull/8768); rejected:
  moving it to m3 and fixing late routing flaws in lite-08).
- ✅ The Playwright bump moved to m1 and
  gates [the release cut](/quest/m3/release/cut.md) instead of this: the cut
  PR's interop lane runs with `CI_STRICT` (`.github/workflows/interop.yml`),
  which fails the route key lane on a Chromium below 158, so only the pinned
  toolchain clears it. As an early signal, before the rename, run the route
  key lane once with Playwright
  1.65.0 or later from npm, which bundles Chromium 158, and put the result in
  the PR. If the tab fails, stop and report it, since only the wire can fix
  the signed transcript. Rejected: keeping the pin in m2, where the freeze
  waits on nixpkgs as well as the cut; dropping the check, which would find a
  transcript flaw only after the freeze. Ended with the route key lane in
  [moq-dev/moq#8987](https://github.com/moq-dev/moq/pull/8987): the
  Playwright quest was deleted, since no lane needs Chromium 158.
- ✅ The wire half of group drops split out as its own quest, which this
  waited on in place of the public drop signal,
  an API change that doesn't touch the wire. It settled without a
  wire-format change ([moq-dev/moq#8774](https://github.com/moq-dev/moq/pull/8774)):
  both publishers already name a Group Stream the subscriber stopped in
  SUBSCRIBE_DROP, which the draft now states, even after a reliable reset.

Decided 2026-11-15 (maintainer, /quest-plan on the whole route layer): ✅
lite-07 carries the redesigned route layer of
[cache-aware multicast](https://github.com/moq-dev/moq/blob/41cc107579/quest/m2/multicast/README.md), and the cut waits
for it (rejected: freezing lite-07 with the path rule and redesigning in
lite-08; freezing lite-07 with no route layer). That redesign removes the
Route Key Parameter, so the 2026-11-10 wait on its symbolic model and the
route key lane's early signal above ended when
[moq-dev/moq#8987](https://github.com/moq-dev/moq/pull/8987) landed.
That epic finished 2026-11-20 with its last child
([moq-dev/moq#9231](https://github.com/moq-dev/moq/pull/9231)), and the cut's
routing wait moved to claim reach (maintainer, 2026-11-20), which
[moq-dev/moq#9290](https://github.com/moq-dev/moq/pull/9290) finished.

Decided 2026-11-16 (maintainer, /quest-plan of the pre-cut audit, which also
audited the lite-07 draft for what it could lose):

- ✅ YIELDED continuations leave lite-07 for lite-08 ([moq-dev/moq#8965](https://github.com/moq-dev/moq/pull/8965)), where they are designed with takeover (rejected: keep them).
- ✅ The `ietf` extension stays, and rides only moq-transport tracks
  (rejected: as it is, where every frame on a relay link carries a record).
- ✅ The `\` path escape is finished rather than
  removed: moq-transport names a track by a tuple, and the escape is how a
  moq-lite path carries one.
- ✅ Subscriber Min Age stays, reversing the 2026-11-14 pick, and
  gains its reader;
  [moq-dev/moq#8839](https://github.com/moq-dev/moq/pull/8839), which
  removed it, was closed.
- ✅ Kept as they are: datagram tracks, including the lite-05/06 bridge (a
  named consumer wants them); all seven lite versions, which keep
  negotiating with today's behaviour; the hidden `.` path prefix; and the
  route plan of [cache-aware multicast](https://github.com/moq-dev/moq/blob/41cc107579/quest/m2/multicast/README.md)
  (rejected: routing as a separately versioned SETUP extension).
- The smaller wire fixes rode [lite-07 by start](https://github.com/moq-dev/moq/pull/8908):
  Max Age as value plus one, no Padding stream or datagram type, a kind in
  the track listing, and drops as spans with no count. GROUP `Frame Start`
  left with YIELDED continuations
  ([moq-dev/moq#8965](https://github.com/moq-dev/moq/pull/8965)).
- Not reopened: AUTH_ERROR's retry codes (2026-11-14) and AUTH_OK's rate
  fields, which wait for lite-08 ([rate grant](/quest/m5/rate-grant.md)).

The padding paragraph above is superseded: lite-07 freezes with no Padding
type, and [the padding probes](/quest/m5/probe-padding.md) bring one back in
the version that ships them.

Decided 2026-11-20 (maintainer, /quest-plan auditing the cache, timestamp,
and switching rules in `rs/moq-net/AGENTS.md` before the cut):

- ✅ The cut waits for groups never overlap, [moq-dev/moq#9264](https://github.com/moq-dev/moq/pull/9264)
  (rejected: after the cut). Group times ([moq-dev/moq#9263](https://github.com/moq-dev/moq/pull/9263))
  puts the strong rule in the draft as a publisher MUST: a group's span,
  [Group Start, End) since 2026-11-21, never overlaps another's. Expiry relies on it,
  and first-party producers keep it ([moq-dev/moq#9317](https://github.com/moq-dev/moq/pull/9317)).
- ✅ The frame cap is not Required, like the warmth port. It landed on
  lite-07-wip in [moq-dev/moq#9402](https://github.com/moq-dev/moq/pull/9402):
  a Range may end at a Position.
- The audit's other gaps change no wire and don't gate the cut: a relay
  asking upstream for a missing group head, the switch's group cap, a
  replaced copy's short group, and expiry by a higher group's lowest
  timestamp. A Min Age join that asks upstream is
  [moq-dev/moq#9265](https://github.com/moq-dev/moq/pull/9265)'s.

Decided 2026-11-21 (maintainer, /quest-plan of the exhaustive pre-cut
full-codebase audit): ✅ this quest fixes the changelog typo at
`drafts/draft-lcurley-moq-lite.md:2380` during the cut. The draft review in
[moq-dev/moq#9553](https://github.com/moq-dev/moq/pull/9553) rewrote that
changelog without the typo.

Decided 2026-11-24 (maintainer, on
[moq-dev/moq#9371](https://github.com/moq-dev/moq/pull/9371#issuecomment-7146881312)):
✅ land that PR's origin ranking now and have the cut wait for the router to
rank one claim prefix's filings as one tier, since the draft now says copies
of one claim rank together wherever each is filed (rejected: keep the
origin's deepest-filing rule until the router lands; fix the router in that
PR).

Decided 2026-11-24 (maintainer, /quest-plan of the exhaustive `moq-net`
subscribe/fetch audit): ✅ the cut waits on
the lite-07 subscribe and fetch redesign (finished with [moq-dev/moq#9719](https://github.com/moq-dev/moq/pull/9719))
(rejected: bugfixes only without wire changes; drop). That epic freezes
`Previous Delta` on `GROUP` headers, requires `RESET_STREAM_AT` for opened
Group Streams (superseding the 2026-11-14 `SUBSCRIBE_DROP` note for publisher
and peer resets), removes `FETCH` (`0x3`) and `SUBSCRIBE_SKIP` (superseding the
2026-10-20 `SUBSCRIBE_SKIP` note), allows `Anchor::Position` with `Frame == 0`
and exclusive `End` plus one-shot `SUBSCRIBE` + immediate `FIN`, moves
`Priority` and `Group Order` onto each `Range` and `Retune`, and adds judged
`Max Age` to `SUBSCRIBE_DROP(OLD)`.
Superseded 2026-11-26: no `Previous Delta`; the previous group's `GROUP_END` proves the gap, `SUBSCRIBE_DROP(SKIP)` (`0x3A`) covers the rest (removing `SUBSCRIBE_SKIP` `0x3`), and a drop names a group a plain reset may have lost.

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS and lite-07 audit):
✅ the cut also waits on
the Identity rename and 256-byte cap ([moq-dev/moq#9720](https://github.com/moq-dev/moq/pull/9720))
(renaming `Instance` to `Identity`, capping it at 256 UTF-8 bytes for public
keys, and hashing it in `moq-hls` URLs; rejected: keeping `Instance`, 1024-byte
cap, raw URLs, no wire cap) and on
metadata-only subscriptions ([moq-dev/moq#9758](https://github.com/moq-dev/moq/pull/9758)) plus its
subscriber API ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)) (reversing the 2026-11-25
deferral to `m3` / lite-08 because `moq-hls` live and archive/VOD indexing is
an immediate consumer and `moq_subscription` changes the C ABI; rejected:
moving only the wire into `m2`, leaving both in `m3`).

Decided 2026-11-25 (maintainer, the pick round on
[moq-dev/moq#9553](https://github.com/moq-dev/moq/pull/9553)): ✅ the cut waits
for unsigned lite timestamp deltas, so lite-07's
`FRAME` timestamp deltas freeze unsigned, so the timestamps they produce never
decrease (rejected: the next wip version after the cut).

Decided 2026-11-27 (maintainer, on
[moq-dev/moq#9794](https://github.com/moq-dev/moq/pull/9794)): ✅ Every
first-party decoder reads `cts` while lite-07 publishers keep writing `legacy`;
publishers switch to `cts` with [lite-08](/quest/m4/cts-encoders.md)
(rejected: first-party encoders on `cts` for lite-07).

Decided 2026-11-27 (maintainer, `/quest-plan` following the frame-0 design pass
on [moq-dev/moq#9794](https://github.com/moq-dev/moq/pull/9794)): ✅ the cut
also waits for keying groups by frame 0,
which creates published groups eagerly from frame 0, omits the first `FRAME`
delta at `Frame Start = 0`, removes zigzag from lite-07, and drops `seek(start)`
before 0.22 (rejected: folding it into #9794; dropping it).

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ the cut also waits for routing every lite-07 SUBSCRIBE through TrackRun (deleting `OneShotFetch` / `#serveOneShotFetch` to eliminate `#9687`'s `FIN` timing race and Rust/JS `Largest` divergence) and lite-07 timestamp mismatch egress and proven ledger bounds (fixing `#9794`'s `MALFORMED_TRACK`/`INTERNAL_ERROR` egress codes and `#9686`'s proven-ledger gap folding and draft clarity).

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants): ✅ the cut also waits on proving strict lite-07 wire-affecting implicit invariants (finished in [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)) with `kio::model` and Verus (cache/gap-proof soundness, non-overlapping group spans and timestamps, per-range subscription/drop/reset accounting, and peer-reachable wire bounds) so wire flaws are caught before freeze (rejected: moving all invariant proofs after `0.22.0`; checking all non-wire `moq-net` or `moq-auth` invariants before freeze).

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-freeze `moq-lite-07` vs `moq-transport` audit): ✅ the cut also waits on dropping sequence numbers from datagram tracks ([#9965](https://github.com/moq-dev/moq/pull/9965)) so `Track Datagram` carries one key (`Timestamp`) matching `Group Start` and `moq-transport` `OBJECT_DATAGRAM.Group ID`, collapsing `datagram::Producer::append`/`insert` into `write` across Rust, JS, `moq-e2ee`, `js/e2ee`, `moq-ffi`, `libmoq`, and bindings, while keeping the `lite-05/06` datagram bridge for released `moq-ffi`/`libmoq` clients and suppressing same-name mixed `moq-transport` datagram egress only for kind-aware sources (rejected: keeping `Sequence` + `Timestamp` on `lite-07`; omitting `Timestamp` only on scale-less tracks; keeping `append`; deleting the `lite-05/06` datagram bridge, which breaks released `moq-ffi`/`libmoq` datagrams; serving mixed same-name stream+datagram tracks from kind-aware sources over `moq-transport`). Kept unchanged on `lite-07`: `TRACK_INFO.Refresh` + `Refresh Interval` (rejected: boolean `Dynamic` flag, which moves filtering off edge relays), separate `(Kind, Track Name)` namespaces for stream and datagram tracks on `lite-07` (rejected: forbidding same-name collisions on `lite-07`), and `SETUP.Role` (used by `moq-relay` and `moq-auth`). Non-breaking `ietf/` fixes join `m3` ([ietf-relayed-datagrams](/quest/m3/ietf-relayed-datagrams.md), [ietf-hygiene-fixes](/quest/m3/ietf-hygiene-fixes.md)).

Decided 2026-11-30 (maintainer, `/quest-plan` on group aborts and per-group error storage): ✅ the cut also waits on group-skip-and-drop, replacing `SUBSCRIBE_DROP`'s `Error Code` and optional `Max Age` on `moq-lite-07-wip` with three error-code-free messages (`SUBSCRIBE_DROP` `0x2`, `SUBSCRIBE_SKIP` `0x3`, and `SUBSCRIBE_OLD` `0x5` with plain `Max Age` in ms), removing per-group error codes and tombstones across Rust, JS, FFI, and wrappers, and keeping Track and Session errors intact (rejected: keeping `SUBSCRIBE_DROP` `Error Code`; single `SUBSCRIBE_DROP` with `Reason` varint; dropping `Max Age` staleness dedup; deferring wire cleanup past `0.22.0`).

Decided 2026-12-02 (maintainer, /quest-run): ✅ `relay-lost-range-update` no longer blocks the 0.22.0 cut; it moves to m3 once its open claim ([moq-dev/moq#10176](https://github.com/moq-dev/moq/pull/10176)) finishes or is released, unless that fixes it. The hang never reproduced inside moq, and its regression tests from [moq-dev/moq#10051](https://github.com/moq-dev/moq/pull/10051) stay (rejected: keeping the cut blocked until a downstream trace, whether the maintainer or an agent takes it; the trace itself stays the open claim's call).

Done in [moq-dev/moq#10176](https://github.com/moq-dev/moq/pull/10176): it fixed `relay-lost-range-update`, so the quest is deleted rather than moved to m3.

Decided 2026-12-02 (maintainer, /quest-run): ✅ the two remaining lite-07 proof families (cache-gap-soundness (finished in [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)), range-accounting (settled in [moq-dev/moq#10447](https://github.com/moq-dev/moq/pull/10447))) keep gating the freeze, and only a counterexample that needs a lite-07 wire change blocks it (implementation fixes go to m3), since this area changed the wire on 2026-12-02 ([moq-dev/moq#10307](https://github.com/moq-dev/moq/pull/10307)'s history-floor start) and [moq-dev/moq#10346](https://github.com/moq-dev/moq/issues/10346) may need another; #10346 is settled before the freeze. The release reviews that need no frozen wire (api-review, feature-review, feature-flags) start now instead of after m2 (rejected: keeping every release review behind m2; moving the proofs to m4 and freezing without them).

Decided 2026-12-02 (maintainer, `/quest-import` pre-`0.22.0` triage): ✅ [moq-dev/moq#10346](https://github.com/moq-dev/moq/issues/10346) needs no `moq-lite-07` wire change: `Joined(start, 0, max_age)` with `Position(end, 0)` `End` is already valid on the lite-07 wire and combines with a local arrival-order staleness hold in [widened-recovery-max-age](/quest/m3/widened-recovery-max-age.md) (`m3`), clearing this quest's `#10346` wait (rejected: blocking freeze on a wire change).

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10443](https://github.com/moq-dev/moq/issues/10443)): ✅ claim-advance-race (done in [moq-dev/moq#10495](https://github.com/moq-dev/moq/pull/10495)) joins `m2` and gates freeze, stopping `claim.advance()` identity rotation on job retirement and giving each job's stream its own identity instead of lending the claim's identity (revising [moq-dev/moq#8063](https://github.com/moq-dev/moq/pull/8063); rejected: keeping `claim.advance()` with refusal tolerance).

Decided 2026-12-04 (maintainer): ✅ start the lite-07 cut now, without waiting
for cache-gap-soundness
([moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)), the last
child of lite07-wire-invariants (finished in [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)),
which leaves Required. The rename is mechanical: if #10446 needs a lite-07
wire change, it lands before the cut PR or the cut PR picks it up.
[moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) also changes
lite-07's track-end wire (without SUBSCRIBE_ABORT in its final shape), so it
lands before or together with the cut PR.

## Related

- [Takeover](/quest/m4/group-takeover.md) - a later lite version may let a group stream take over for another group; lite-07 freezes without it (maintainer, 2026-11-13)
- [The moq.pro mesh runs lite-07](/quest/m5/lite07-mesh.md) - the deployment condition that follows this
