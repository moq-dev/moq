# kixel-net

Media-agnostic networking primitives, poll-native transport traits, the sans-IO path-vector router shared below `moq-net`, and the `kixel-00-wip` link.

Disable the default `unsafe` feature to check UTF-8 when reading inline paths
and use safe storage in `kio`. The `async` feature is independent.

## Link

[`link`](https://github.com/moq-dev/moq/blob/main/rs/kixel-net/src/link/mod.rs) runs [draft-lcurley-kixel](https://github.com/moq-dev/moq/blob/main/drafts/draft-lcurley-kixel.md) over any
`transport::poll::Session`: byte streams, datagrams, and MoQ share one connection, each with its
own streams, grants, and claims. The dialing end calls `link::connect` and the accepting end
`link::Accept`. Poll the `Driver` each returns to run the link. The wire is unpublished and
changes freely until `kixel-00`, so `link`, `stream`, and `datagram` need the private `_kixel` feature and are
exempt from semver outside the moq crates: any release may break other users of them.

[`stream`](https://github.com/moq-dev/moq/blob/main/rs/kixel-net/src/stream/mod.rs) carries 1:1 byte streams (tunnels) over those links. A `Switch` holds an end's
or a relay's links: attach each one, then `dial` a path or `claim` a prefix and accept what is dialed beneath it.
[`datagram`](https://github.com/moq-dev/moq/blob/main/rs/kixel-net/src/datagram/mod.rs) carries 1:1 datagram flows the same way, for what copes with loss.
[`moq_net::link`](https://github.com/moq-dev/moq/blob/main/rs/moq-net/src/link.rs) carries MoQ over the same links.

Its decoders and driver are [fuzzed](https://github.com/moq-dev/moq/blob/main/rs/kixel-net/fuzz/README.md).

## Routing model checks

Run the ordinary Rust tests with `just rs test -p kixel-net --lib`. To isolate the
models, add `-E 'test(multicast_search) | test(remote_floor) | test(turnover) | test(coalesced_snapshots) | test(copies)'`.
The three larger, ignored meshes run in `just test route-sweep`.
These are bounded checks of the Rust machines. The unbounded route algebra
has a [separate proof](https://github.com/moq-dev/moq/blob/main/rs/kixel-net/verify/route-algebra/README.md).

- `multicast_search` explores all orders of FIFO delivery, per-router flush
  and reader timeout. The initial interest exchange travels with the flush.
  Each mesh has one publisher and one claim path. The triangle and five-relay
  diamond allow one claim change and one link change (the diamond's shared
  link). Nightly also starts before the first flush, allows any diamond link
  to change and allows two triangle link changes, in separate searches.
  A two-relay line permits withdrawal and republication. Two cuts on a
  settled triangle witness a temporary next-hop cycle. With both links to
  relay 0 closed, relays 1 and 2 select each other, but a request naming 0
  stops at the first neighbour. Each search follows requests from every
  visible claim, including during churn.
- Each directed queue, flush and timer is independently weakly fair.
  Churn may stop at any prefix. Eventually the network stays quiet and each
  connected reader sees and can route to every live claim. This assumes
  reliable ordered sessions until close, finite churn and no bound on delay.
  The search uses klaw's 128-bit state matching, with relative deadlines,
  the router's revision history and the reader's record of ended claims.
  It omits derived indexes (checked by the router), counters used only for
  measurement and traffic logs.
- `remote_floor_drain_and_limits` interleaves an older relay's DRAIN, which is ignored, a session-2
  closure and session-3 replacement with a delayed session-1 route changing
  between 3, 31 and 32 hops. Both streams carry a near-saturated claim.
- `turnover` races two ordered streams to the same neighbour. One schedule
  family delays the old withdrawal, GOAWAY and close against epoch 2.
  Another uses the same epoch on both streams and races staleness, recovery
  and either close. The driver confirms service immediately. A flush can
  split any receive burst, and work waits only where one is due.
- `copies` takes one router through every order in which client, grant and
  mesh sessions start, end and lose one claim filed at two nested paths,
  turn draining, and close and reopen. A flat list of claims says what an end
  closes. What the announcing relay holds, its clients' claims included, is
  served until it lets go, and a copy held back stays hidden until its holder
  lets it go. The clock never moves and every claim is at one
  epoch, so the search needs no bound on churn.
- `coalesced_snapshots` partitions each short input sequence into every
  possible flush and interleaves individual pops and mute. One origin and
  one claim exercise route resets, revisions, scoped restarts, revocation
  and regrant. These short scripts coalesce immediately. A separate check
  fills the normal raw queue to 64 with a route, 31 revisions and a marker.
  It pops one or two messages and varies the next revision's flush to cover
  both sides of the conversion threshold. The reference peer applies
  every unbatched change. A revocation retires unsent snapshots but keeps
  marker responses. Every prefix is also drained and compared. Output
  drains within a flush and a pop per change pushed.

A failure prints the shortest event prefix or a lasso. Replay it from the
named fixture using the printed steps (`P` is the publisher), or step through
`violation.replay()` in the test. The short stream and writer searches rebuild
the real objects from their input history so branches share no mutable state.
