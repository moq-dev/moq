# Rattle crates

Crates written in [Rattle](https://github.com/kixel-ai/rattle), whose proofs `snek` checks. Each is a folder here with
its own `snek.toml`; the root [`snek.toml`](../snek.toml) pins what they share.

| Crate | Ports |
| --- | --- |
| `kio` | `rs/kio`'s instants, deadlines, and wall-clock times |
| `paths` | How `rs/kixel-net` splits a path into segments, and how `rs/moq-auth` strips a prefix from one |
| `kixel_net` | `rs/kixel-net`'s paths, prefixes, grants, identities, node IDs, and rates |
| `kixel_route` | The claims and prefixes of `rs/kixel-net/src/route`, and its Agda route algebra (`verify/route-algebra`) |
| `kixel_relay` | `rs/kixel-net/src/route/relay.rs`, one broadcast's or prefix's route state |
| `kixel_node` | `rs/kixel-net/src/route/node.rs`, its outbox, and `goaway.rs` |
| `moq_coding` | `rs/moq-net`'s variable-length integers, bounded reader and writer, timestamps, and error codes |
| `slab_store` | The slabs that `rs/moq-net` keeps frame payloads in (`src/model/frame/segment.rs`) |
| `rangemap` | crates.io's `rangemap` 1.10, with a `before_mut` it lacks |
| `waiters` | Nothing: readers that wait for one owner's changes, and the duty to wake them |
| `live_track` | Nothing yet: the newest groups of a track, for one writer and many readers, and a ring of only their times |
| `live_datagrams` | Nothing yet: the newest datagrams of a track, for one writer and many readers |
| `group_cache` | Nothing yet: the past groups of many tracks, within a budget of bytes that can change |
| `fetch_coalesce` | Nothing yet: who waits for which fetch of a track, so that viewers share them |
| `scope_view` | Nothing yet: what whoever holds a scope may see or publish, and permits that end when it narrows |
| `route_node` | Nothing yet: the one table of an origin's routes, which says where each request goes and what each peer is told |
| `health_monitor` | Nothing yet: moves a track away from a peer that sends no payload while another has some |
| `track_bridge` | Nothing yet: the one writer of a live track, which asks upstream once and moves to another route in the middle of a group |
| `track_reader` | Nothing yet: one range of a track, out of the cache, fetches, and the live track |
| `moq_wire_lite` | What the adapters for `moq-lite-01` to `-07` in `rs/moq-net/src/lite` share: ranges, feeds, fetches, and the streams of a session |
| `moq_wire_lite06` | `moq-lite-01` to `-06`, and how two peers agree on a version if their transport doesn't say it |
| `moq_wire_lite07` | `moq-lite-07`, with its routes |
| `moq_lite08_wire` | Nothing yet: each message of `moq-lite-08` |
| `moq_host` | Nothing yet: what a node keeps, as an origin, sessions and tracks that its workers lock one by one, for `rs/moq-net` to be the Rust around. It has all that a node does for its own publishers and readers, for peers of `moq-lite-01` to `-08` and of `moq-transport`, and for relays over `kixel-00`: groups, datagrams and lists of tracks, tracks made and groups brought on demand, deflate, one budget for all caches, and another source once one ends, leaves or stalls |
| `moq_lite08` | Nothing yet: a session of `moq-lite-08` without I/O, between a peer and the tracks, cache and routes of a node |
| `kixel_moq` | Nothing yet: what `moq-lite-08` adds between the relays of a mesh, which is the path that a stream took |
| `moq_wire_ietf_wire` | The control messages of `rs/moq-net/src/ietf`, for `moq-transport` drafts 18, 20, 22, and 23 |
| `moq_wire_ietf_data` | The same for subgroups, datagrams, fetches, and properties, and the `ext` that carries properties through relays |
| `moq_wire_ietf_session` | Nothing: the streams and requests of one `moq-transport` session |
| `moq_wire_ietf_names` | Nothing: namespaces, tokens, and which broadcast a request is about, on top of `route_node` |
| `moq_wire_ietf` | Nothing: tracks between a `moq-transport` session and `track_bridge`, `track_reader`, and `live_datagrams`, and lists of the tracks that a peer has |
| `parity` | Nothing: it runs the ports through scripts, for the tests [below](#tests) |
| `live_cases` | Nothing: it runs the live rings through scripts, and gives safe Rust calls to them |
| `cache_cases` | Nothing: it runs the cache and the coalescer through scripts, and gives safe Rust calls to them |
| `route_cases` | Nothing: it runs three relays and their clients, and a monitored track, through scripts |
| `bridge_cases` | Nothing: it runs one relay with all of these crates through scripts, and gives safe Rust calls to it |
| `lite07_cases` | Nothing: it is a relay on all of these crates that speaks `moq-lite-01` to `-07`, for tests against `rs/moq-net` |
| `ietf_cases` | Nothing: it runs relays with `moq-transport` and native sessions between them, and peers that say anything, through scripts |
| `lite08_cases` | Nothing: it joins `moq-lite-08` sessions into relays with all of these crates, and gives safe Rust calls to them |

A `kixel_*` crate never depends on a `moq_*` one, and `moq_coding` knows no wire version and nothing of
`moq-transport`. The exception is `kixel_moq`, which carries MoQ over a mesh and knows nothing of its routes. All that is
known of `moq-transport` is in the `moq_wire_ietf*` crates, and none of the others depends on them.

No Rust or JS uses them yet: the hand-written Rust is what ships, and Rattle proves only the port. A crate's `ported.txt`
pins the Git hash of each file it ports. When one of those changes, `just rattle` fails until you carry the change into
the crate and update the hash. `moq_coding` leaves out the decode errors for auth tokens, the encoder into a borrowed or
fixed slice, and the `Error` and `TimestampError` enums with the `Timestamp::tick` and
`Usable` that only they use, though their files are pinned. `kixel_relay` adds what only `route_node` needs: publish grants
that cover part of a claim, ways that a request avoids while there is another, and whether it waits for one that was lost,
which the Rust refuses at once.

`just rattle` checks them all: those hashes, that `https://mir.moq.dev` has the MIR each commits the hash of, and, on
x86-64 and ARM64 Linux and ARM64 macOS, that they prove. `just check` runs it when this folder, a ported file, `snek.toml`, or the
flake's `rattle2` input changes. No login is needed. The first proof downloads about 450 MB.

After an edit, `snek prove CRATE` proves a crate. One that Rust, C, or JS is made of, by an `[rs]`, `[c]`, or `[js]` in
its `snek.toml`, also commits hashes in its `mir/`: `snek prove --write` updates those, and `snek upload` publishes the
MIR, which takes the store's `SNEK_R2_*` credentials. Only `parity`, `live_cases`, `cache_cases`, `route_cases`,
`bridge_cases`, `ietf_cases`, `lite07_cases`, `lite08_cases`, and `moq_host` have one. The rest are libraries that they use, so an edit
to one of them takes a `snek prove --write` and a `snek upload` of each that `just rattle` names too.

## What is proven

Rattle proves the 64-bit MIR that its compiler makes of these crates and of the parts of `core` and `alloc` they use: that
it has no undefined behavior, that it never panics or always returns where a crate says `#![never_panics]` or
`#![total]`, and what the crate's `specs/` state. It proves nothing about the Rust that ships, a 32-bit target, or what
turns MIR into a program. The rest is only tested.

Of the group cache it proves this, for any calls in any order:

- **Bytes:** what a shard holds weighs exactly what it counts, and never more than its capacity, right after a `resize`
  too. The capacities of the shards add up to no more than the cache's, and each gets at least half of an equal part. With
  none, nothing is ever held.
- **Answers:** for any track that agrees with all that was put in, a look-up by key, by time, or for the oldest group gives
  what the track would, or misses. It says that there is no group only if there is none. A group that isn't complete never
  proves where the next one starts, and a truncated one is only ever a fallback.
- **Wakes:** a `Ticket` can't be dropped, so a path that forgets a waiter for `poll_charged` doesn't compile. `close` gives
  back all of them.

And of the coalescer:

- **Fetches:** a track has at most 16 at once, and the spans that they claim never overlap.
- **In-flight streaming:** arriving pulled groups are held in a bounded in-flight table (`MAX_INFLIGHT` per track), and Rattle's
  linear frame types ensure every slab slice is released on detach, leave, cancel, drop, or close.
- **Clipping:** a piece of a span is left out only if the cache holds it or nothing is there, for any track that agrees with
  the cache.
- **Priority:** once there is nothing more to send, upstream knows the highest priority of those who wait for each fetch.
- **Viewers:** whoever waits does so for a fetch that is still open, and gets an `Owed` that can't be dropped when it ends,
  fails, or the track closes.

An owner can still ignore whom `due`, `settled` or `close` tells it to wake, and a track that breaks its own word gets
whatever answer it led to. The coalescer keeps a few words for each request, and doesn't limit how many there are: each comes
on a stream that its peer had credit for.

Of the live rings it proves this, for any calls in any order:

- **Groups:** a key is taken once, late or not, for as long as the track lives, and none has a previous group whose key
  isn't lower. No reader gets a group twice. One that its publisher takes back counts as a new arrival, so whoever had it
  hears of that too.
- **Windows:** a group's frames weigh no more than its window, or are just one, which weighs at most 128 bytes and 64 KiB
  above 33 MiB. Its first frame's number goes up by one for each that goes, and a frame has at most 32 MiB.
- **Bytes:** each call gives back to `slab_store` exactly the slices that it let go of, and `close` all of them.
- **Readers:** none changes the track, and one that has a `max_delay` never drops the newest group for it. A group that its
  publisher took back is never the newest, and doesn't push that one out. A reader of datagrams is told exactly how many
  it missed.
- **Wakes:** each change gives an `Owed` for each reader that waits. That type can't be dropped, so a path that forgets one
  doesn't compile.

An owner can still lose a whole ring without `close`, which leaks its slices, and can ignore what `settle` tells it to wake.

Of the scopes, routes, and monitor it proves this, for each call on its own:

- **Scopes:** a path is allowed only if the scope and each that it lies within is live and covers it, and a derived scope
  lies within its parent and all of that one's. A revoked scope is gone for good: no later call brings it back or gives its
  number to another, and it can't be set. A permit is active only while its scope allows its path, right after a change
  too.
- **Decisions:** a request never goes back over the session that it came from. A `Ticket` and a `Permit` can't be dropped,
  so a path that forgets one doesn't compile. Each ticket that is given out pends, and waking its broadcast moves all that
  pend for it, and no other, to those that the caller is told of.
- **Wakes:** `settle`, which each change of routes, sessions and scopes ends with, leaves nobody waiting on a broadcast
  that a touched claim covers, and gives the caller an event for each of them. It wakes whoever waits for a route alone
  once any route may have moved. A new penalty gives an event for each who waits on its broadcast.
- **Loops:** a path of relays never has more than 32, and none takes a request on that already crossed it.
- **Numbers:** the counter behind the numbers of broadcasts and tracks gives one out only while nobody refers to it, and
  counts each reference and release. That each of the origin's own routes keeps the number of its broadcast until it ends is
  only tested.
- **Monitor:** payload settles what a peer owes only once it gets as far as the timestamp that is owed. Timing neither
  settles nor delays a debt, and begins none at a timestamp that the active peer already sent. A wait is never more than 64
  times what it began at.

The route node doesn't limit how many claims a peer gives or is told of. `RouteNode::held` counts them, also those that the
peer's grant doesn't cover, and its session has to close a peer past the limit of the link, which spans more than one
service: `Usage` in `rs/kixel-net/src/link/heard.rs` does so in the Rust that ships.

An owner can still ignore whom `event` tells it to wake or cut off. It is only tested that the pieces add up: that the
router reports each change that a decision can see, so that a claim is touched whenever its answer changes, that what a
peer is told of has a way, that relays agree, and that the monitor's moves help.

Of the track bridge and the track reader it proves this, for each call on its own:

- **Frames:** a frame goes into the live track only from one of the track's two sources, and only if it is the very next one of
  its group. The active source is let go of for the next one only if that has begun, and for each open group either goes on from
  where the track is or the active one has nothing left.
- **Peers:** a peer that comes to read gets the first line only if that doesn't ask the peer itself.
- **The cache:** it gets a group only from its first frame on, and with the ending that the track has. Only a route of this
  process makes a cut group `Declared`, and one from a peer is `Truncated`.
- **Routes:** a decision of the route node ends a line only if that has no source left. While the decision is pending, the line
  stays as it is.
- **Delay:** upstream isn't asked to keep groups for longer than their publisher allows.
- **Groups:** a reader gets a group from the cache or a fetch, an in-flight pulled stream, or the start of a live one, only
  if it wasn't done with its key, and then it is. No call has it forget a key, so it gets none twice. A live group is always
  below where the reader stops.
- **The end:** a reader is told that it had all only once it is done with every key from where it starts up to where it stops,
  or up to where its live groups begin and the live track ended. The two parts meet at one key, which never changes once it is
  known.

It is only tested that these add up: that a reader gets all that it wants, that it is told of what it doesn't get, and that
it is woken for both. An adapter has to keep to what the docs of `track_bridge` and `track_reader` ask of it.

Of the adapters for `moq-lite-01` to `-07` it proves this, for any bytes and any order of calls:

- **No panic, no endless loop:** a session takes whatever its peer sends.
- **Limits:** a subscription has at most 16 ranges at once, and a session keeps what came of at most 262,144 streams that its
  peer opened. No message is read that says it is longer than its limit, which is 64 KiB for all but the first announcements of
  `moq-lite-01` and `-02`. At most 64 datagrams wait to go out, each track remembers how at most 256 groups ended, and a
  `moq-lite-07` session holds at most 100,000 listed tracks across all `TRACKS` streams.
- **Permits:** what a subscription, a `TRACK`, a `TRACKS` listing, or a datagram track writes goes through a function that takes
  a `Pass` (or linear `TrackReply`/`Listing` holding a `Permit`), and there is one only while the route table has that permit
  active.
- **Edges:** a group has a known previous one only if the versions below 7 count it, or if `moq-lite-07` said that nothing is
  between them, by `GROUP_END` or by `SUBSCRIBE_SKIP`.

All else about them is only tested: that they write the bytes that the Rust which ships reads, that what they ask of the core
is what the peer asked for, that a `SUBSCRIBE_OLD` from upstream counts as no more than a `SUBSCRIBE_DROP`, and the other limits
on what a peer can have them hold, such as that of its prefixes, which `moq_wire_lite*` name where they apply. What inflates a `moq-lite-07` track for a peer
below it is `flate2`, in the Rust around the adapter: the adapter says how large each frame has to become, and the Rust stops
there.

Of `moq-lite-08` it proves this. No bytes of a peer make a session panic or loop forever, and:

- **Messages:** whatever a message's `encode` writes, its `decode` reads back as the same message, and leaves what comes
  after it. That holds for each but `SETUP`, whose parameters may come in any order, and for the path of a mesh. A group's
  `Prev` is below its key, a frame's size is in bounds, concrete `SUBSCRIBE` `End` bounds stay representable (`< 2^64 - 1`
  exclusive), `SUBSCRIBE_DROP` rejects `End <= Start` and unknown reasons, and a path that is read names at most 32 relays,
  each once.
- **Permits:** what a unified `SUBSCRIBE` (live, cached, historical, timing, or `Mode::Info`) or a listener of datagrams is
  sent goes through a function that takes a `Pass`, and there is one only while the route table has the permit active. So
  nothing of a track is written in a step after its scope went, also in the middle of a group.
- **Streams & credit:** a `Half`, the sending side of a stream, can't be dropped, so a path that neither ends nor resets one
  doesn't compile. Neither can a permit or a request that waits. Unidirectional stream credit tracks control headroom, live
  headroom, and priority preemption (`TOO_FAR_BEHIND`), keeping open Group Streams per subscription bounded (`<= 256`). A
  slice of a frame can be dropped, and then its slab is never freed, so it is only tested that each is released.

It is only tested that a session does what the draft says: which bytes close it, in what order it answers, and that what it tells
the parts of a node adds up to a track. The session holds no bytes of a stream that it can't read yet. They stay with the
transport, so its stream credit is what bounds them, and a transport has to give each stream at least `MIN_WINDOW`. It has to
offer them again once `resumed` names the stream. An owner has to end what a peer reads before `RouteNode` forgets that peer,
and tells its peers of a mesh by itself who leaves.

Of the `moq-transport` adapter it proves this, whatever a peer sends:

- **Survival:** no call panics or runs forever, and no payload is lost track of: each piece of a slab that a stream brings goes
  to the engine or back to the slab.
- **Properties:** the `ext` of a track has at most 4 KiB, and the properties of an object at most 64 KiB. What makes an
  object's `ext` fit another draft leaves it as it is within one draft.
- **Scopes:** the checks that let a peer publish a namespace, or ask for what is in one, say yes only if the peer's scope
  covers it at that time.
- **Tokens:** a session knows at most 16 at once.

It is only tested that both ends mean the same by their bytes, and that requests, groups, and datagrams come out right. A
host has to keep to what the docs of `Link` and `Transport` ask of it.

`Router::standing` in `kixel_relay` alone decides where a request goes, what a client is shown, and what a relay is told
of the claims it holds, so a claim that stands as available has a way or a ticket for either. The exception is a relay that
can't be told that a claim has no way (`Port::reach` is false): one that speaks `moq-lite-07`, or a `kixel-00-wip` whose
`SETUP` didn't offer it, as the previous release's doesn't. That one may hold a claim that is `Unroutable`, and hears so at
once when it asks, so that it fails over without a wait. [#14811](https://github.com/moq-dev/moq/issues/14811) tracks the
proof of this and of what the router reports.

| Not proven | Tested by |
| --- | --- |
| `mir2rs`, which makes Rust of the MIR, and `rustc` after it | `rattle/parity/tests`, `rattle/live_cases/tests`, `rattle/cache_cases/tests`, `rattle/route_cases/tests`, `rattle/bridge_cases/tests`, `rattle/ietf_cases/tests`, `rattle/lite07_cases/tests`, `rattle/lite08_cases/tests`, and `rattle/moq_host/tests`, in debug, in release, under AddressSanitizer, and (some cases) under Miri |
| That a port does what the Rust it ports does | `route/node/parity.rs` in `rs/kixel-net` and `coding/parity.rs` in `rs/moq-net` |
| That `rangemap` does what crates.io's does | `rattle/parity/tests/ranges.rs` |
| That the specs of the live rings say what we want of them | `model.rs` and `feed.rs` in `rattle/live_cases/tests`, against naive copies, and `tail.rs` there |
| That a reader that looks, lets others run, and then waits always wakes | `rattle/live_cases/tests/wakes.rs`, in every order of 2 readers and up to 3 writes, of which the last ends the ring, by [klaw](https://github.com/kixel-ai/klaw) |
| That the cache hits when it could, evicts what was used longest ago, ages groups, and answers `LiveBack` | `rattle/cache_cases/tests/cache.rs` |
| What the coalescer asks of upstream, step by step, including out-of-order lane completion, mid-group late-join sharing, upstream backpressure vs shared-lane front shedding, mid-group `Position(key, k)` reconnect recovery, and permanent vs retryable drops | `rattle/cache_cases/tests/fetch.rs` |
| That each viewer gets all that it asked for, and upstream sends no group twice while viewers share it (including out-of-order streaming pulls and mid-group reconnects) | `rattle/cache_cases/tests/model.rs`, in every order of a few events, by [klaw](https://github.com/kixel-ai/klaw) |
| That whatever a peer is told of has a way or a ticket, be it a client or a relay that can be told of a lost way, that any other relay is refused at once instead, and that no change of an answer leaves a waiter behind | `rattle/route_cases/tests/random.rs`: `near_holds` lets a script play all neighbours of one relay, and asks for each broadcast on behalf of each peer after every step |
| That relays which lose their ways fail over without a wait, a dead end or a circle, whichever of them can say so | `mesh_holds` there, with four relays and their links, and the `_fails_over` tests of `model.rs` in every order of a few events, by [klaw](https://github.com/kixel-ai/klaw) |
| That a request goes only to who may serve its path, a narrowed scope takes back all that it allowed and a widened one nothing, a hostile client harms no other, what was lost isn't said to have ended, and relays reach all that any serves once they settle | `rattle/route_cases/tests/random.rs`, and `model.rs` in every order of a few events, by [klaw](https://github.com/kixel-ai/klaw) |
| That a track leaves an encoder that hangs, also for one that joins late, and only for one that has more. That a peer which refuses probes isn't asked again at once, and that a stall counts once, however many tracks of a broadcast it holds up | The same |
| That each reader gets every group that it wants once and whole, or is told, for each start, end, order, and capacity, with one fetch upstream however many ask, and that a route can end in the middle of a group with no frame sent twice | `reads.rs`, `failover.rs`, `streaming.rs`, and, for a single relay at its limits, `edges.rs` in `rattle/bridge_cases/tests`, which join up to 4 relays into a network and compare what readers get with what the publisher made |
| That cached, live open, and in-flight pulled groups stream concurrently out of order (with ordered `Past::serve_ordered` preserved for single-stream IETF `FETCH`), that slow readers drain `> 32 MiB` pulled groups via backpressure while stalled shared-lane readers shed, that mid-group upstream loss resumes at `Position(key, k)`, that bounded reads stream open live groups and clamp cold-relay backfills via `Largest Key` / `Mode::Info`, that `Max Delay` exempts historical groups below the live threshold and snapshot pulls, and that `Permanent` vs `Retryable` drops preserve cache honesty | `rattle/bridge_cases/tests/streaming.rs`, `edges.rs`, and `model.rs` by [klaw](https://github.com/kixel-ai/klaw) |
| The same, whichever stream arrives first, whenever readers come and go or routes end, come back, or stall, and if streams are lost. Nobody waits for what never comes | `any_order_of_streams` in `failover.rs` there, with random schedules, and `model.rs` in every order of a few events, by [klaw](https://github.com/kixel-ai/klaw) |
| That each version of `moq-lite` below 8 is what `rs/moq-net` speaks, both ways: live, back, bounded, changed and compressed tracks, frame sizes alone, `moq-lite-07` `TRACKS` listings, datagrams of `moq-lite-05` to `-07`, routes that fail over, tokens, and the answers to what isn't there | `interop.rs`, `older.rs` and `pinned.rs` in `rattle/lite07_cases/tests`, with up to 4 relays between endpoints of `rs/moq-net`, and `corpus.rs`, on the bytes in `rs/moq-net/fixtures/lite.json` |
| That a peer which floods a session, or bends what it sends, harms only itself, and nothing of it stays | `hostile.rs` there, and the `a_bent_session` tests of the others |
| `flate2`, and that a frame inflates to no more than it said | `a_compressed_track_is_inflated` in `older.rs` there |
| That what one `moq-transport` session writes another reads, for each pair of drafts and through native relays, whichever stream arrives first, and that a reader gets what it would without `moq-transport` | `drafts.rs` in `rattle/ietf_cases/tests` |
| That properties of tracks, objects, and datagrams get through relays, unchanged to the same draft, and to another one only those that mean the same there | `proxy.rs` there |
| That a peer which sends nonsense harms only its own session, that requests, tokens, and namespaces are answered as the drafts say, and that a list of a peer's tracks has all of them or fails | `peer.rs` there, where a test writes each byte that the peer sends |
| That the codecs agree with `rs/moq-net` | `vectors.rs` there, with the bytes of its tests and of `vectors/protocol/ietf.json` |
| That a request waits for one of the origin's own routes only if that would serve it once announced, and that such a route keeps the number of its broadcast | `own_holds` in `random.rs` and `own_routes_keep_to_their_scopes` in `model.rs` there, against a naive copy |
| Which bytes of a peer close a `moq-lite-08` session and which end one stream (including rejecting deleted `0x3`/`0x23 FETCH` with `NOT_SUPPORTED`, deleted `SUBSCRIBE_SKIP`, invalid `End` bounds, mismatched `SUBSCRIBE_OK` `Resolved End`, invalid `SUBSCRIBE_DROP`, and bare `FIN` on open-ended non-`Info` subscriptions), that an answer which is cut short counts as malformed, and that `SETUP` reads back as it was | `rattle/lite08_cases/tests/violations.rs`, and the scripts of `wire_cases` |
| That a client gets its grant, claims, live group and a bounded unified `SUBSCRIBE` with the first packets that come back, that cached groups arrive immediately while missing groups pull upstream, that partial pulled groups stream frame 0 immediately while later groups complete out of order, that mid-group upstream loss resumes at `Position(key, k)` without truncation or duplicates, that `Max Delay` exempts historical backfill below `Live Key` while expiring live/reconnect backlog and uni stream credit protects live groups and `GOAWAY`, that pull backpressure drains slow readers without eviction, that bounded `End = Latest` streams open live groups and delayed uni stream acceptance settles via subscriber-side span accounting, that future `End = Time(T)` waits live and empty tracks answer `SUBSCRIBE_OK` immediately, that `Mode::Info` sends zero `GROUP` streams, that `SUBSCRIBE_DROP(Permanent)` retracts open streams with `SKIP` (`0x3A`) and caches empty while preserving contradicting complete copies and `Retryable` never caches, that opaque `ext` and compressed bytes cross three `kixel-00` hops unchanged, that timing needs no payload, that a 3-relay `SUBSCRIBE_PATH` loop ends (`#13406`), that `Position(G, k)` fails over on `GOAWAY`, and that a narrowed `ScopeView` stops mid-group at once | `rattle/lite08_cases/tests/flows.rs`, with up to 4 relays |
| The same, in whatever order streams arrive while clients come and go, groups retract, uni stream credit tightens, clocks advance, and routes and grants end. A group that was open when a connection broke may lack its rest if a newer one was open too, and then the client is told | `any_order_and_any_pieces` there, in pieces down to a byte, and `model.rs` in every order of a few events, by [klaw](https://github.com/kixel-ai/klaw) |
| That a node brings groups, datagrams, lists, ends and gaps from a publisher of any version through a relay to a viewer of any other, as far as both can say them | `pairs.rs`, `cast.rs`, `lists.rs` and `times.rs` in `rattle/moq_host/tests` |
| That a frame needs no lock of the origin, that each link of a ring carries a group once, that a reader goes on over another way, and that a peer that bends what it sends leaves nothing behind | `locks.rs`, `rings.rs`, `failover.rs` and `hostile.rs` there |
| That a node talks to the `rs/moq-net` that ships over each draft of `moq-transport`, and begins `moq-lite-08` streams with the numbers of `vectors/protocol/lite08.json` | `interop.rs` and `vectors.rs` there |

## Tests

Each script in `parity/src` reads a case's bytes as a list of steps, takes them, and writes down all it can see. Rattle's
interpreter ran every case, and `parity/mir/cases.txt` has a hash of each answer. `just rattle-rust` checks that the
translated Rust answers the same, and so does the Rust that ships, which the scripts also compile against: `api.rt` and
`codec.rt` name what they call, and the `api.rs` and `codec.rs` of the Rust tests give the same names to the Rust. So a
script uses only what is both Rattle and Rust. `live_cases`, `cache_cases`, `route_cases`, `bridge_cases`, `ietf_cases` and
`lite07_cases` and `lite08_cases` work the same way, but nothing ships that they could compare with. `lite07_cases` is also a
relay with `rs/moq-net` at its ends. The `_faults` functions of `route_cases` check what has to hold after each step instead,
and `ROUTE_CASES=1000000` runs that many random scripts of them rather than a few thousand. For `any_order_of_streams` of
`bridge_cases`, `SEEDS=100000` does so, `SEED=8` runs one alone, and `TRACE=1` prints each step that a relay takes.

The Rust harnesses and their build and test helpers share `rattle/Cargo.toml` and `rattle/Cargo.lock`. Keeping the helpers
in the same workspace makes Cargo's crate hashes independent of the checkout path. The root workspace still builds
without `snek`. Run Cargo with a harness's `--manifest-path` to select just that member and its dependency features.

`just check` and `just ci` run `just rattle` and pass the changed crates to `just rattle-rust CRATE...`. Each harness that depends on
one of them runs in debug and release. Use `just rattle-rust --list CRATE...` to see which, or omit the crates to run them
all. On Linux, use `CHECK_MODULES=rattle_miri just ci` to run Miri on the affected harnesses with the flake's pinned
nightly Rust. Weekly and `just gate` run Miri on every harness. Weekly also runs `just rattle-rust asan`, which needs
a nightly Rust with `rust-src`.

To add a case, add a line with the function and the input in hex to `cases.txt`, and `snek prove --write CRATE` adds
the answer. A `miri` at the end of the line runs it under Miri too, so keep that to short ones.

`live_cases/benches/fanout.rs` counts what a message costs each reader, on one worker and on several:

```bash
nix run .#swole -- sim -- --manifest-path "$PWD/rattle/live_cases/Cargo.toml"
```

`just rattle-rust` runs each of its benchmarks once. No CI job compares the counts until the rings ship in `rs/moq-net`.
