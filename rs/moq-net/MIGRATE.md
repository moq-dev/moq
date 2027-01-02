# Migrating moq-net

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Checking frame sizes before publishing

Use `moq_net::frame::MAX_FRAME_BYTES` for the 32 MiB wire limit on one uncompressed frame.
The live-tail cache budget `group::MAX_CACHE_BYTES` stays internal.

### Session retagging updates publisher identity

`Session::retag(tier, label)` now takes a third `publisher: impl Into<Option<String>>` argument and updates the opaque publisher identity along with the session's tier and label. Pass `None` to clear the identity.

### A refused local timestamp is `Error::Timestamp` ([#14799](https://github.com/moq-dev/moq/pull/14799))

A local write whose timestamp its track refuses fails with `Error::Timestamp(TimestampError)` instead of `Error::Stream(StreamError::TimestampMismatch)`, and `Error::stream()` returns `None` for it.
`track::Info::rescale`, `datagram::Info::rescale`, and `group::Producer::finish_at` do too.
`TimestampError::Start` carries the newest group's start and the lowest start an append still takes. `StreamError::TimestampMismatch` now only means a peer's frame, and is still what the readers of a group ended by the mistake see.

```rust
// Before
Err(Error::Stream(StreamError::TimestampMismatch)) => restamp(),
// After
Err(Error::Timestamp(TimestampError::Start { lowest, .. })) => restamp_at(lowest),
Err(Error::Timestamp(err)) => return Err(err.into()),
```

### `transport::poll::Session::send_datagram` is gone ([#14733](https://github.com/moq-dev/moq/pull/14733))

Send with `send_datagram_buf`, which takes any `bytes::Buf`: `session.send_datagram_buf(&mut payload, options)`.
A custom transport implements it directly, as it no longer has a default. Consume the whole buffer on success:

```rust
fn send_datagram_buf(
	&self,
	payload: &mut dyn bytes::Buf,
	options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
) -> Result<(), Self::Error> {
	// A transport that needs contiguous bytes copies them out.
	let payload = payload.copy_to_bytes(payload.remaining());
	...
}
```

## 0.3 -> 0.22

### The `async` feature is opt-in ([#7607](https://github.com/moq-dev/moq/pull/7607))

`async` is no longer a default feature. Enable it to keep the sessions (`Client`, `Server`, `Session`), `clock::run`, the announcement `Stream` adapter, and every async wrapper such as `next_group`, `read_frame`, or `closed`:
`moq-net = { version = "0.22", features = ["async"] }`.
Without it the `goaway`, `setup`, `server`, and `session` modules are private too, since only sessions hand out their types.
Each wrapper is generated from its `poll_*` method, which stays available without the feature, and its docs live on that poll.
`frame::Consumer::read_all`, `track::Demand::closed`, and `track::Ordered::finished` gain theirs as `poll_read_all`, `poll_closed`, and `poll_finished`.
`moq-tokio`'s `net` feature enables it for you.

### `moq_net::time` is `moq_net::clock`, on kio's clock ([#5681](https://github.com/moq-dev/moq/pull/5681), [#7027](https://github.com/moq-dev/moq/pull/7027), [#8220](https://github.com/moq-dev/moq/pull/8220), [#9969](https://github.com/moq-dev/moq/pull/9969))

The `time` module is `clock`: `moq_net::time::{Instant, Driver, run}` are `moq_net::clock::{Instant, Driver, run}`.
`clock::Instant`, which every poll driver, cache, and stamp takes, is `kio::clock::Instant` instead of `std::time::Instant`.
Read the clock with `Instant::now()`, and convert at a std boundary with `Instant::from_std(at)` and `instant.into_std()`.
It has no `+` or `-` with a `Duration`: use `checked_add` (`None` past the clock's range), `saturating_add`, `checked_sub`, or `saturating_sub`. Subtracting two instants still gives a `Duration`, saturating at zero.

```rust
// Before
let deadline = std::time::Instant::now() + timeout;
// After
let deadline = moq_net::clock::Instant::now().saturating_add(timeout);
```

### `moq_net::bytes` and `moq_net::kio` are no longer re-exported ([#8247](https://github.com/moq-dev/moq/pull/8247))

Depend on `bytes` 1 and on the `kio` release moq-net uses, and import from them: `moq_net::bytes::Bytes` is `bytes::Bytes`, and `moq_net::kio::Waiter` is `kio::Waiter`.

### No `wasm32` target ([#7475](https://github.com/moq-dev/moq/pull/7475))

moq-net no longer builds for `wasm32-unknown-unknown`. Browser applications use `@moq/net`.

### No `VarInt`

Varints are plain `u64`s.
Use `moq_net::varint::decode_quic(buf)` and `moq_net::varint::encode_quic(v, buf)`, which fails past `2^62 - 1`.

### `Error` names each stream and session code once ([#9969](https://github.com/moq-dev/moq/pull/9969), [#10682](https://github.com/moq-dev/moq/pull/10682))

The flat `Error` variants that repeated a `StreamError` or `SessionError` code are gone, so a condition found here and the same code received from a peer read the same:

| Before | After |
| --- | --- |
| `Error::Cancel`, `NotFound`, `Unauthorized`, `Old`, `Evicted` | `Error::Stream(StreamError::Cancel)`, and so on with the same name |
| `Error::Unroutable`, `FrameTooLarge`, `GroupTooLarge`, `TimestampMismatch` | `Error::Stream(StreamError::Unroutable)`, and so on with the same name |
| `Error::Unsupported` | `Error::Stream(StreamError::NotSupported)` |
| `Error::App(code)` | `Error::Stream(StreamError::App(code))` |
| `Error::GoawayTimeout` | `Error::Session(SessionError::GoawayTimeout)` |
| `Error::InvalidPath(InvalidPattern)` | `Error::Path(path::Error::Wildcard)` |
| `Error::InvalidJoiningRequestId` | none: a moq-transport-only code, now internal |

A match that listed both spellings keeps one. `Error::ProtocolViolation`, `TooManyRequests`, `Version`, `WrongSize`, `MalformedTrack`, and `GoingAway` stay flat: each is a verdict this side reached, distinct from a session the peer closed or a stream the peer reset with that code, which reads as `Error::Stream` or `Error::Session`. `Error::Lagged` stays flat too.

Elsewhere in this guide a bare code such as `TimestampMismatch` or `Unroutable` names its `Error::Stream(StreamError::_)` form.

Rather than matching variants, ask `Error::retry()`, which returns a `Retry`: `Same` (the source failed to deliver, so asking again may succeed), `Reroute` (only another route continues it), or `Never` (the answer judged the request, so it repeats).

### `Error::SessionClosed`, `FrameOpen`, `TooManyParameters`, and `SessionError::KeyValueFormatting` are gone ([#6020](https://github.com/moq-dev/moq/pull/6020), [#6482](https://github.com/moq-dev/moq/pull/6482), [#8955](https://github.com/moq-dev/moq/pull/8955))

Drop their arms. Nothing produces `Error::SessionClosed`: a group cut because its session closed reads `Error::Session(SessionError::Cancel)` (see "One lifecycle vocabulary"). `Error::FrameOpen` is gone because a group has one writer. `Error::TooManyParameters` and `DecodeError::{ExpectedData, Missing, Unsupported}` were never produced.
A peer closing with the removed `KeyValueFormatting` code (0x4) reads as `SessionError::Unknown(0x4)`.

### One lifecycle vocabulary ([#6750](https://github.com/moq-dev/moq/pull/6750), [#7081](https://github.com/moq-dev/moq/pull/7081))

`closed()` on `group::Producer`, `group::Demand`, `track::Producer`, and `track::Demand` waits for the outcome and returns `Result<()>`, where it returned an `Error`: `Ok(())` once the end settles (a finished group; a track whose declared end was reached with every group below it finished), or the error that ended it. Match on the result where you awaited the error or treated `Error::Dropped` as a clean end; `poll_closed` returns `Poll<Result<()>>`.
A session closing, locally or by its peer, ends the tracks, open groups, and fetches it received with `Error::Session(SessionError::Cancel)` instead of a clean end: treat it as the session going away.

### A clean session close is `Error::Session(SessionError::Cancel)` ([#6498](https://github.com/moq-dev/moq/pull/6498), [#9969](https://github.com/moq-dev/moq/pull/9969))

`Session::closed()`, and the error from `Session::close()`, is `Error::Session(SessionError::Cancel)` for every clean close, whichever side closed, and when the runtime drops the driver. When this side closed the session, `closed()` reports this side's reason: the `abort` error, or the protocol failure that ended it.

### Transport failures keep their meaning

Handle `Error::IdleTimeout` separately from `Error::Transport`. A local transport close is session cancellation, not clean end-of-content.
Converting a transport failure to `StreamError` gives `Unroutable` rather than `Internal`, so retry or re-resolve that route where you classified stream errors.

### Broadcasts close without a cause (#4152)

`broadcast::Producer::abort` and `broadcast::Producer::finish`, a deprecated alias for `close()`, are removed: call `close()`. A broadcast has no finished state and its end carries no cause.
`broadcast::Consumer::is_finished` is gone, and `closed()` on `broadcast::Consumer` and `broadcast::Requests` (was `Dynamic`) returns `()`.
To end content cleanly, finish each track, keep the producer for as long as late readers should find it, then close it; `moq_mux::Linger` does this for a hang broadcast.

### One `origin::Route` handle owns each publication ([#7806](https://github.com/moq-dev/moq/pull/7806), [#8292](https://github.com/moq-dev/moq/pull/8292))

On the publishing side ownership runs origin → route → broadcast. `origin::Producer::{create_broadcast, publish, dynamic}`, `broadcast::Producer::{announce, unannounce}`, and `origin::Dynamic` are gone.
`origin.route(path, options)` returns an `origin::Route` that owns its broadcast. Dropping its last clone retracts it, and so does closing its broadcast; a broadcast producer alone no longer keeps it announced, so hold the route for as long as the content should stay up.
A prefix served on demand is an `origin::Claim`, from `origin.claim(prefix, options)`.

| Before | After |
| --- | --- |
| `origin.publish(path, Route::default())` | `origin.route(path, RouteOptions::default())?`, then `route.broadcast()` |
| `origin.create_broadcast(path)?` then `broadcast.announce(route)?` | `origin.route(path, RouteOptions::hidden())?` then `route.announce()?` |
| `broadcast.unannounce()` | `route.withdraw()` |
| `Route::default().with_cost(c)` | `RouteOptions::default().with_cost(c)`, or `route.set_cost(c)?` |
| `origin.dynamic(prefix, route)?` | `origin.claim(prefix, RouteOptions::default())?` |
| `dynamic.update(route)?` | `claim.set_cost(c)?` |
| `dynamic.requested_broadcast().await?` (`Result`) | `claim.requested().await` (`Option`, `None` once the claim is retracted or the origin's `Driver` dropped) |
| `request.accept(broadcast)` | `request.serve(broadcast)` |

A request can also be answered with an exact route of its own, a job: `request.route(RouteOptions::hidden())?`, fill `route.broadcast()`, then `route.announce()?`. Created visible, it announces at once. Unless its options name an identity, it mints its own, a stream of its own: a remote reader that resolved the path through the claim is reset onto the job once it announces, so a remote reader should `follow(path, None)`. The claim keeps its identity as its jobs start and end. `request.route` fails with `Unroutable`, refusing the requesters, when the job would cost more than its claim at the claim's exact path. Dropping a `Request` or a hidden job route before it announces refuses the request.
A route and a claim keep their identity across `withdraw()` and `announce()`: re-announcing continues the same stream, and a new run is a new route.

The route metadata a reader receives is `origin::RouteInfo` (was `origin::Route`, a struct with public `hops` and `cost`). Read it with `identity()`, `cost()`, and `available()`; applications cannot build or edit one. `Route::{with_hops, with_cost, is_anonymous, source}`, the public `hops` field, `origin::Source`, and `Cost::{MAX, DRAIN}` are gone: a route's hop chain is internal, and a draining route keeps its cost and ranks last.

```rust
// Before
let broadcast = origin.create_broadcast("live/alice")?;
broadcast.create_track("catalog.json", info)?;
broadcast.announce(Route::default().with_cost(5))?;
// After
let route = origin.route("live/alice", RouteOptions::hidden().with_cost(5))?;
let catalog = route.broadcast().create_track("catalog.json", info);
route.announce()?;
```

### Routes carry an identity and a per-identity epoch ([#4942](https://github.com/moq-dev/moq/pull/4942), [#7489](https://github.com/moq-dev/moq/pull/7489), [#9720](https://github.com/moq-dev/moq/pull/9720))

Every route carries an `Identity`: non-empty text of at most 256 UTF-8 bytes naming one continuous run of group keys at its path, like a cloud instance ID that survives a reboot.
A route mints a random one when it is created and keeps it across withdraw, re-announce, and reconnect, so most publishers set nothing.
A publisher that continues its group keys across restarts may name a stable one with `RouteOptions::default().with_identity(identity, epoch)`, raising `epoch` on each run; within one identity only the highest epoch is eligible.
Read it with `Route::identity()`, `RouteInfo::identity()`, and `broadcast::Info::identity`; the epoch is never readable.
A session of moq-lite 06 or older, or moq-transport, whose wire carries no identity, mints one per announcement; `Identity::is_minted()` is true only for those. Parsing text always builds a named identity, which never equals a minted one.
`origin::Consumer::request(path, identity)` and `follow(path, identity)` take `None` to accept whichever identity wins the path, or an `Identity` to refuse every other one.

### Request handlers are `requests()` ([#6752](https://github.com/moq-dev/moq/pull/6752))

Rename `broadcast::Producer::dynamic()`, `track::Producer::dynamic()`, and `track::Request::dynamic()` to `requests`, and their handles `broadcast::Dynamic` and `track::Dynamic` to `broadcast::Requests` and `track::Requests`.
`origin::Producer::dynamic(prefix, route)` and `origin::Dynamic` are `origin::Producer::claim(prefix, options)` and `origin::Claim`; see "One `origin::Route` handle owns each publication". How a `track::Requests` handler serves misses changed too: see "A track's request handler serves runs of missed groups".

### An origin relays other peers' routes over moq-lite-07 only as a proxy ([#10595](https://github.com/moq-dev/moq/pull/10595))

moq-lite-07 is the default version, and on it a session sends its peer only the routes to its origin's own claims. An application that relays between sessions through one origin sets `origin::Config::proxy` to `true`, as moq-relay does, so a peer also gets the routes the origin learned from other peers. An application publishing its own broadcasts leaves it `false`. Older versions advertise everything either way.

```rust
let mut config = moq_net::origin::Config::default();
config.proxy = true;
```

### Origin links, roles, the route hold, and a route's source ([#6470](https://github.com/moq-dev/moq/pull/6470), [#9053](https://github.com/moq-dev/moq/pull/9053), [#9477](https://github.com/moq-dev/moq/pull/9477))

`origin::Producer::peer()` is `with_link(origin::Link::Peer)`, and `upstream()` is `with_link(origin::Link::Upstream)`. The last call wins, so a `Peer` link no longer leaves an upstream handle upstream.
`moq_net::Role` is `moq_net::setup::Role`.
`origin::Config::update_hold` and `origin::DEFAULT_UPDATE_HOLD` are no longer public: the hold stays 300 ms, and only a route that arrived over a hop chain (moq-lite 03 to 06, moq-transport) waits it out. Drop any assignment to the field.
`origin::Source` and `Route::source()` are gone. To handle each broadcast once, on the node that ingests it, read `origin::Consumer::local()`, which hides every route a peer or upstream announced, including one announced in-process through a `Link::Peer` or `Link::Upstream` handle. To tell which session a route entered through, read `origin::RouteInfo::peer_node()`: the `NodeId` that session assigned its peer (what `Session::peer_node()` reports) when a session landed the route on a `Link::Peer` or `Link::Upstream` origin, else `None`. It attributes sessions and is not a local-only filter: a route announced in-process through a peer handle reads `None` too.

### An origin has a Node ID, not a `Hop` ([#8007](https://github.com/moq-dev/moq/pull/8007), [#8959](https://github.com/moq-dev/moq/pull/8959), [#9467](https://github.com/moq-dev/moq/pull/9467), [#9477](https://github.com/moq-dev/moq/pull/9477))

`Hop`, `Hops`, `InvalidHop`, and `origin::HopLimit` are gone. Every node id is a `moq_net::NodeId`, which is never 0 (`NodeId::new(u64) -> Option<NodeId>`, `NodeId::get()`, and `From` both ways with `NonZeroU64`). An origin's is random for each run.

| Before | After |
| --- | --- |
| `origin::Config::new(Hop::new(id)?)`, `Config::new(Hop::random())`, `Config::from(hop)` | `origin::Config::default()`, which mints a random Node ID per `Producer` |
| `config.hop` | none: a Node ID kept across runs would merge them on moq-lite-07 |
| `config.max_hops = HopLimit::new(n)?` | `config.max_hops = NonZeroUsize::new(n).context(..)?`; above 32 acts as 32 |
| `origin.hop().id()` (`Producer` or `Consumer`) | `origin.node().get()` |
| `Client::with_peer_hop(hop)`, `server::Handshake::with_peer_hop(hop)` | `with_peer_node(NodeId)` |
| `server::Handshake::peer_hop()` (`Option<Hop>`) | `declared_node()` (`Option<NodeId>`): the id the peer declared for itself |
| none | `Session::peer_node()` (`NodeId`): the id this end assigned the peer, pinned by `with_peer_node` or random per session |

A route's hop chain is no longer readable (see `origin::RouteInfo`).

### Origin caches use `None` for no ceiling ([#8265](https://github.com/moq-dev/moq/pull/8265))

`origin::Config::cache_duration` and `broadcast::Info::cache_duration` are `Option<Duration>`, `None` (the default) imposing no ceiling. Replace `Duration::MAX` with `None`, and wrap a bound in `Some(..)`.

### Route cost is one value (#4661)

`Cost` is opaque: construct it with `Cost::new` and read it with `value()`.
The `warm` and `cold` fields are gone.

### A path is one broadcast (#4741)

Broadcast identity is the path, whatever the publisher or first hop.
A publisher that restarts its group numbering must publish under a new broadcast name, or a new identity.

### Announcements are a listing; `follow` tracks who serves a path ([#7678](https://github.com/moq-dev/moq/pull/7678), [#8369](https://github.com/moq-dev/moq/pull/8369))

`origin::Consumer::announced()` lists paths: it yields `announce::Event::Present(Announce)` or `Absent(Announce)` in place of `announce::Update { prefix, captures, route, kind }`, and `announce::Kind` is gone. An `announce::Announce` carries `prefix` and `route` (an `origin::RouteInfo`); `captures` went with patterns ([#9800](https://github.com/moq-dev/moq/pull/9800)).
Map `Kind::Announced` to `Present` and `Kind::Retracted` to `Absent`, and drop `Kind::Updated` handling: a route's cost changing, or another identity taking the path over, keeps it present. `Absent` also reports a path this origin lost (its session closed), not only one its publisher withdrew. `announce::Event` is `#[non_exhaustive]`.
Resolve a listed path with `consumer.request(path, None)`, or hold `consumer.follow(path, None)?`, whose `available()` returns `Result<Option<broadcast::Consumer>, Error>`: each `Some` is the broadcast of whichever identity serves the path next, and `None` reports the path going offline (or, when pinned to an identity, another one taking it over). The first call never returns `None`. After a resolution failure, such as a handler refusing the path, the next `available()` waits for the serving route to change instead of asking the same handler again, so keep the follower rather than dropping it.

```rust
// Before
while let Some(update) = announced.next().await {
    if update.kind.is_active() {
        play(consumer.request_broadcast(&update.prefix).await?);
    }
}
// After: one follower task per present path, stopped when the path goes absent.
let mut playing = HashMap::new();
while let Some(event) = announced.next().await {
    match event {
        announce::Event::Present(a) => {
            let mut following = consumer.follow(&a.prefix, None)?;
            let task = tokio::spawn(async move {
                while let Some(broadcast) = following.available().await? {
                    play(broadcast);
                }
                Ok::<_, moq_net::Error>(())
            });
            playing.insert(a.prefix, task);
        }
        announce::Event::Absent(a) => {
            if let Some(task) = playing.remove(&a.prefix) {
                task.abort();
            }
        }
        _ => {}
    }
}
```

A relay or stats exporter that forwards every route change reads `consumer.routes()`, an `origin::Routes` stream of `origin::RouteEvent { kind, announce }`, where `kind` is an `origin::RouteKind`: `Start`, `Update` (cost, epoch, or availability changed in place), `Restart` (another identity serves the prefix), `End` (the origin withdrew it), or `Offline` (this origin let go of it: its session closed or every path was lost). `RouteKind` is `#[non_exhaustive]`; treat `Offline` like `End` to keep the old behavior. `RouteInfo::available()` is false while the network has lost every path to the route's origin but may recover one: the announcement stays, ranked last, and requests through it may fail until it turns available again.

### A path resolves with `request` or `follow` ([#6445](https://github.com/moq-dev/moq/pull/6445), [#7172](https://github.com/moq-dev/moq/pull/7172))

| Before | After |
|---|---|
| `origin::Consumer::request_broadcast(path)` | `request(path, None)` |
| `origin::Consumer::routed_broadcast(path)` | `request(path, None)` to resolve one identity, or `follow(path, None)?` to follow the path across identities |
| `origin::Consumer::routed(path)`, then `request_broadcast(path)` | `follow(path, None)?.available().await` |
| `origin::Consumer::routed(path)` to read the `Route` | `announced()`, keeping the `announce::Event::Present` whose `prefix` is the path |

`request(path, identity)` resolves one publisher identity. It owns the discovery of its path and retries as the routes covering the path change, so it no longer fails at once when no route covers the path yet: it fails with `Unroutable` only once discovery has synced with no covering route.
Drop a `routed` wait or an `announced()` stream held only so a request could resolve.
A selected handler's explicit refusal, including a dropped `origin::Request`, is final; a request no longer waits for the routes to move after one.
`follow(path, identity)` returns an `origin::Following`, whose `available()` yields the broadcast each identity serving the path in turn.
`Requesting` is the owned task `request` returns: `Requesting::is_queued` is gone, and `poll_ok` takes `&mut self`.
A route updated to another identity refuses the requests its handler still holds with `Unroutable`.

### `announced()` lists only routes in scope ([#7266](https://github.com/moq-dev/moq/pull/7266))

`origin::Consumer::announced()` and `routes()` report only routes at or beneath the consumer's scope. A route above it, such as a prefix route at `room` seen by a consumer scoped to `room/lobby`, is no longer listed, though requests still resolve through it.
Code that routes requests or forwards announcements asks for every route that could serve a path in scope with `consumer.covering()`. A consumer rooted at the origin root with no narrower scope sees no difference.

### A client session asks only about what its readers watch (#6165)

On moq-lite, a client session no longer asks its peer for announcements under its whole subscribe scope at connect.
It asks only under the prefixes its subscribe origin's readers watch, with `announced()`, `request`, or `follow`, and stops asking 2s after nothing at or beneath a prefix is watched.
`request(path, identity)` watches its own path while it resolves, so it finds a broadcast the peer serves with nothing else watching first; no `announced()` stream is needed beside it.
A broadcast resolved through a discovered route keeps its path watched until dropped.
A server session, and a client fed into an origin handle `with_link(origin::Link::Peer)` or `with_link(origin::Link::Upstream)`, still asks for everything it may, so a relay discovers as before.
Serving another session's request is not a watch, so a client that relays what it discovers to its own sessions should feed its client session `origin.with_link(origin::Link::Upstream)` (or `Link::Peer`) instead of a plain handle.
moq-transport sessions, and moq-lite-03/04 sessions (whose announce streams mark no initial set), are unchanged.

### A bare track handle is not demand (#5820)

Holding a `track::Consumer` sends nothing and no longer keeps the producer used.
Only a query, subscription, or fetch made from it counts, until it is dropped.
Hold one of those, such as `track.subscribe(None)` or `track.info()` to only learn its info, for as long as you want the track.

### A broadcast's request handler sees requests when they are made (#5820)

`broadcast::Consumer::track` no longer enqueues a request.
`broadcast::Requests::requested_track` (was `broadcast::Dynamic::requested_track`) yields it once the handle queries, subscribes, or fetches.

### `Path` and `Relative` have no lifetime

There is one owned `Path` type: a short path is stored inline and a long one shares a reference-counted buffer, so cloning stays cheap.

- `PathOwned`, `Path<'a>`, and `Path<'static>` are all `Path`; `RelativeOwned` and `Relative<'a>` are `Relative`.
- `Path::{to_owned, into_owned, borrow}` and the `Relative` equivalents are gone: drop the call, or `clone()` a `&Path` you need to keep.
- `Path::new`, `Relative::new`, `Path::join`, and `Path::resolve` return `Result<_, path::Error>`. `Path::new` copies its argument; use `Path::from_static("room")` for a literal, which borrows it and panics on a path it refuses.
- `From<&str>`, `From<&String>`, and `From<String>` for `Path` and `Relative` are `TryFrom`, with `path::Error` as the error.
- `AsPath` is gone. Origin entry points such as `route`, `claim`, `scope`, `mount`, `request`, and `follow` take `impl TryInto<Path, Error: Into<Error>>`, so `&str`, `String`, `Path`, and `&Path` still work: a string past `Path::MAX_BYTES` or `Path::MAX_PARTS` fails with `Error::BoundsExceeded`, and another refused spelling with `Error::Path(..)`. Other functions that took `impl AsPath`, such as `stats::Tier::new`, take `impl Into<Path>`: pass a `Path` or `&Path`.
- `origin::{Producer, Consumer}::absolute` and `announce::Consumer::absolute` return `Result<Path, Error>`.
- `Path::{has_prefix, strip_prefix, join, relative}` take `&Path`: write `path.has_prefix(&Path::from_static("room"))`.

### Building a `Path` refuses non-canonical spellings ([#6648](https://github.com/moq-dev/moq/pull/6648), [#7037](https://github.com/moq-dev/moq/pull/7037))

`Path::new`, `Relative::new`, and `TryFrom` fail with `path::Error::EmptySegment` on a leading, trailing, or doubled `/` instead of collapsing or trimming it, and with `path::Error::InvalidEscape` on a `\` before anything but `\` or `/`, so a path has one spelling; the empty path is still the root. Origin entry points report these as `Error::Path(..)`, and `Path::from_static` panics on them.
Pass a prefix without a trailing `/`: `Path::from_static("room")` covers `room/cam`. Spell references without boundary slashes (`./source`, not `./source/`), escape a literal `\` as `\\`, and build a path from pieces with `Path::join` rather than `format!`, since an empty piece is the root and adds no segment.
`Path::head(n)` returns the path's first `n` segments.
moq-lite decoding, on every version, refuses a path with an empty segment or a lone `\` as a protocol violation, and moq-transport decoding refuses a namespace field ending in `/`, which escapes to one.

### Paths fit 4096 bytes and 32 segments ([#6927](https://github.com/moq-dev/moq/pull/6927), [#9969](https://github.com/moq-dev/moq/pull/9969))

`Path::MAX_BYTES` is 4096, moq-transport's namespace limit, and `Path::MAX_PARTS` is 32, so every path fits every wire. Building a longer path fails with `path::Error::TooLong`, and a deeper one with `path::Error::TooDeep`, from `Path::new`, `join`, and `resolve`; `from_static` panics. `Relative` stays unbounded in depth. Keep broadcast paths within both limits.
A moq-transport namespace whose escaped path would exceed them is refused when decoded, and a SUBSCRIBE, TRACK\_STATUS, FETCH, or PUBLISH whose namespace and track name exceed 4096 bytes together fails that request with `Error::Encode` instead of being sent. Decoding a path past either bound fails with `BoundsExceeded`.

### Published names refuse navigation segments

Broadcast creation and route publication refuse literal `.` and `..` segments, including segments in the producer's root.
Resolve relative references before publishing, or rename broadcasts that used these segments.

Rust reports `Error::Path(path::Error::Navigation)`; the existing protocol error codes carry the refusal to a peer.

Path normalization, relative references, and subscription paths retain their semantics.

### `Path::parts` never splits at an escaped `/` ([#8962](https://github.com/moq-dev/moq/pull/8962))

A `\/` in a path is part of its segment, not a separator, so `Path::parts`, `head`, `has_prefix`, `strip_prefix`, and relative resolution give different results for a path holding one; a path without `\` is unchanged.
`Path::parts` returns the named `path::Parts` iterator.
Code that split a broadcast path by hand at `/` uses `Path::parts` (or `path::parts` on a `&str`), and `path::unescape` to read a segment's content.
A prefix naming a moq-transport namespace field that holds `/` escapes it, as in `room/a\/b`.

### Scopes, grants, and stats exclusions take prefixes ([#9251](https://github.com/moq-dev/moq/pull/9251), [#9800](https://github.com/moq-dev/moq/pull/9800))

Scopes are path prefixes, not wildcard patterns. `moq_net::{Pattern, Patterns, InvalidPattern}` are gone; use `moq_net::{Prefix, Prefixes, InvalidPrefix}` (also under `moq_net::path`), and `moq_net::path::parts` to split a path into its segments, then `path::unescape` to decode each one. A `Prefix` covers a path and every path beneath it, the empty prefix covers everything, and parsing one holding a `*` fails with `InvalidPrefix::Wildcard`.

- `origin::{Producer, Consumer}::scope(root, &prefixes)` takes `&Prefixes`, and `allowed()` returns `Prefixes`. For a shape a prefix cannot express, such as `*/camera` or `**/*.chat`, a discovery scope can use the enclosing prefix and filter `announce.prefix` yourself; an authorization scope must list each authorized prefix instead, since the enclosing prefix grants requests and publishing on its whole subtree.

- `announce::Announce` has no `captures`: derive what they held from `announce.prefix`.

- A path holding `*` is refused where a broadcast or route is published with `Error::Path(path::Error::Wildcard)`, which replaces `Error::InvalidPath(InvalidPattern)`.

- `stats::Config::with_exclude` takes a `Prefix`, and `stats::Config::exclude` is `Prefixes`.

- `request` and `follow` refuse a path whose rooted form exceeds 32 segments with `Error::BoundsExceeded`.

```rust
// Before
let scoped = origin.scope("room", &Patterns::from(Pattern::subtree("live")?))?;
let everything = Patterns::from(Pattern::all());
// After
let scoped = origin.scope("room", &Prefixes::from("live".parse::<Prefix>()?))?;
let everything = Prefixes::all();
```

### Groups are keyed by their start and created from their first frame ([#8638](https://github.com/moq-dev/moq/pull/8638), [#9848](https://github.com/moq-dev/moq/pull/9848), [#9967](https://github.com/moq-dev/moq/pull/9967), [#9961](https://github.com/moq-dev/moq/pull/9961))

A group's identity is where it starts in its track's timescale, not a sequence number: `group::Info { sequence }` is `group::Info { start }`, so `group.sequence` (through `Deref`) is `group.start`, and `track::Consumer::fetch_group(key, ..)` names a start. Keys can skip. A group a local producer writes starts at its first frame's timestamp, so every write takes a whole `frame::Frame` and a group is created with its first frame:

| Before | After |
| --- | --- |
| `track.append_group()?` then `group.write_frame(ts, data)?` | `track.append_group(Frame::new(ts, data))?` |
| `track.create_group(group::Info { sequence })?` | `track.requests().create_group(Frame::new(ts, data))?` (see "A track producer only appends") |
| `track.write_frame(ts, data)?` | `track.write_frame(Frame::new(ts, data))?` |
| `group.write_frame(ts, data)?` | `group.write_frame(Frame::new(ts, data))?` |

```rust
use moq_net::frame::Frame;

let mut group = track.append_group(Frame::new(keyframe_ts, keyframe))?;
group.write_frame(Frame::new(delta_ts, delta))?;
group.finish()?;
```

To stream a large first frame, `track::Producer::append_frame` takes a `frame::Info` and returns a `frame::Producer`, whose `finish` hands back the group.
Starts strictly increase along `append_group`: one at or below a held group's start fails with `TimestampMismatch`, and it skips every start below it the producer never created, from 0 before the first append. `track::Producer::start_at` is no longer public: the first append skips what lies below it.
A scale-less track (no `timescale`) has no time: pass `Timestamp::unscaled(key)` as each frame's timestamp, every frame of a group carrying its group's key, with keys increasing as sequences did.

`Error::Unsupported` is `StreamError::NotSupported`, which resets a moq-lite stream with the new `NOT_SUPPORTED` code (`0x30`) instead of `INTERNAL`; an older peer reads it as an unknown code.

`Timestamp` changes:

- `scale()` returns `Option<Timescale>`, `None` for `Timestamp::unscaled(key)`.
- `convert`, `as_scale`, `as_secs`, `as_millis`, `as_micros`, and `as_nanos` return `Result<_, TimeOverflow>`, failing on an unscaled timestamp; `Duration::from(ts)` is `Duration::try_from(ts)?`.
- `Timestamp` has no `Ord`: its `PartialOrd` compares across scales and leaves scaled and unscaled unordered. Replace `.max()`, `.min()`, and `.sort()` with `partial_cmp` or `sort_by`.
- `Timestamp::now()` is removed: stamp frames from your own clock, such as the media's presentation time.

### A track producer only appends; out-of-order groups, skips, and drops go through `requests()` ([#9961](https://github.com/moq-dev/moq/pull/9961), [#10112](https://github.com/moq-dev/moq/pull/10112), [#10446](https://github.com/moq-dev/moq/pull/10446))

A `track::Producer` writes in order: `append_group`, `append_frame`, and `write_frame`. Writing below the newest group, and declaring gaps, go through the `track::Requests` handle from `track.requests()` (or `track::Finished::requests()` after a finish):

- `requests.create_group(frame)` creates a group at any start, and replaces one already there; `claim_group(frame)` creates it unless a live group holds the start, returning `None` then; `create_frame(info)` streams the first frame; `has_group(start)` says whether a live group holds it.
- `requests.skip_groups(range)` declares starts the track will never hold, and `group::Producer::skip()` gives up one group you began. Creating a skipped start fails with `Error::Skipped`.
- `requests.drop_groups(range)` says the publisher no longer has those groups. It takes no error, and returns `Result<()>`: naming a group at or past a declared end fails with `Error::Closed`.

A start below a created group that the publisher never produced stays owed while a `Requests` handle lives, since that handle may still create it, so readers wait on it; once the last handle drops, every such start is skipped. Hold the handle only while you may still create those groups.

### A timed track never rewinds; moq-lite-05/06 copies arrive untimed (#5803, [#9028](https://github.com/moq-dev/moq/pull/9028), [#9954](https://github.com/moq-dev/moq/pull/9954))

A group's key is its first frame's timestamp, so group order is media order: `append_group` at or below a group the track holds fails with `TimestampMismatch`, and `@moq/net` throws it the same way. A group received over moq-lite-07 or moq-transport is keyed and checked the same way; a moq-transport group's time is its Group ID.
moq-lite-05/06 carry no media time: a track received over them arrives untimed (`timescale: None`), timed tracks included, its groups keyed by their wire sequence and each frame and datagram stamped `Timestamp::unscaled(key)`. `track::Info::legacy` is gone. A timed track still sends its real timestamps over them, and a scale-less one sends 0.
Read media time from the payload (hang's legacy, LOC, and CMAF containers carry it), or connect over moq-lite-07 end to end: hang's `raw` and `cts` containers read the transport timestamp and need it.
A publisher whose timeline restarts, such as an HLS `EXT-X-DISCONTINUITY` that resets decode times, publishes a new broadcast instead.

### A group's timestamps never decrease ([#9794](https://github.com/moq-dev/moq/pull/9794))

Writing a timed frame below its group's previous frame fails with `TimestampMismatch`. Stamp frames in decode order: a stream with B-frames stamps decode time and carries presentation time in its payload. `group::Producer::latest()` returns the highest timestamp written so far.

### A track is timed or untimed

`track::Info.timescale` is `Option<Timescale>`, `None` for an untimed track, and an undeclared timescale no longer defaults to milliseconds; `Timescale` has no `Default`.
`group::{Producer, Consumer}::timescale()` return `Option<Timescale>`.
A frame or datagram on an untimed track still carries a `Timestamp`: `Timestamp::unscaled(key)`, its group's key with no scale, whose `scale()` is `None`.
A write whose timedness does not match its track fails with `TimestampMismatch`.
Tracks from moq-lite before 07 and moq-transport without `ID_TIMESCALE` arrive untimed instead of stamped with their arrival time.
To keep millisecond timestamps, pass `track::Info::default().with_timescale(Timescale::MILLI)` to `create_track`.

### Timestamps stop at 2^61 - 1 (#6168)

`Timestamp::new`, its `from_*` constructors, `convert`, `checked_add`, and `TryFrom<Duration>` return `TimeOverflow` past `2^61 - 1` instead of `2^62 - 1`, the most every wire version can carry.
A received timestamp past it fails the group as a malformed track.
Clamp timestamps you build from unbounded input to `(1 << 61) - 1`.

### `Timed` moved to moq-json ([#5560](https://github.com/moq-dev/moq/pull/5560), [#8638](https://github.com/moq-dev/moq/pull/8638))

`moq_net::Timed` is removed. Use `moq_json::Timed { value, at }`, which has no clock type parameter and a required `at: Timestamp`: replace `Timed::from(v).at(t)` with `Timed::new(v, t)`.
On an untimed track `at` is `Timestamp::unscaled(key)`, the group key.

### A replacement track keeps its group starts moving forward

The broadcast remembers nothing of an earlier producer of a track's name. A group's start is its first frame's timestamp, so a recreated track writing its current media time continues past the earlier producer's groups. Reusing a start corrupts the broadcast for its readers: keep starts moving forward, or publish under a new track name or identity.

### `track::Position` is built with constructors ([#8638](https://github.com/moq-dev/moq/pull/8638), [#8931](https://github.com/moq-dev/moq/pull/8931))

`track::Position` is `#[non_exhaustive]`: replace a `Position { group, frame }` literal with `Position::new(group, frame)`, or `Position::group(group)` for a group's first frame.
`Position::after`, `after_group`, and `group_end` are removed: `after(g, f)` is `Position::new(g, f + 1)`, and `after_group(g)` is `Position::group(g + 1)`.

`group_end()` bounded a reader's groups; end a subscription's range at the group instead (see "Subscriptions are ranges").

### Track ends use positions

`track::Producer::finish_at` takes a `track::Position` instead of an exclusive group sequence.
Pass `Position::group(n)` where you passed `n`, or a position within the last group to end after a frame.
`Producer::final_sequence()` is `finished()` and returns `Option<Position>`; `Subscriber::finished()` and the ordered reader return `Position` instead of `u64`.
`finish_at` accepts a repeat of the same end and a refinement within the last group; any other second end fails with `Error::ProtocolViolation`, as does an end at or below a group `requests.drop_groups` gave up.

### Finishing a track or group returns a `Finished` handle ([#8276](https://github.com/moq-dev/moq/pull/8276), [#9961](https://github.com/moq-dev/moq/pull/9961))

`group::Producer::finish` and `track::Producer::finish` take the producer by value and return `Result<group::Finished>` and `Result<track::Finished>`, where they took `&self` and returned `Result<()>`.
A finished handle can still be read (`consume`); a `track::Finished` can also `subscribe`, and create an older group below the end through `requests()` (`finished.requests().create_group(frame)`).
`track::Finished` is `#[must_use]`: dropping the last handle releases the track, so new readers no longer find it. Hold it for as long as late readers should.
A `track::Producer` is `Clone`: to finish while keeping a handle, finish a clone; the kept one refuses groups at or past the end with `Error::Closed`.

```rust
// Before
track.finish()?;
group.finish()?;
// After
let track = track.finish()?; // hold while late readers should find it
group.finish()?;
```

### Each group has one writer (#6020)

`group::Producer` no longer implements `Clone`: keep one writer and move it by value between owners, or put it behind a lock when several callers write it.
Use `consume()` to read and `demand()` to watch readers or closure with `closed()`.
`Deref<Target = group::Info>` remains, so `producer.clone()` can now copy the `Info` instead of a writer and fail at a later call; remove those clones explicitly.
`finish` takes the writer by value and returns a `group::Finished` (see "Finishing a track or group returns a `Finished` handle").
Dropping an unfinished writer ends its readers at once with `StreamError::Cancel`, as `abort()` does, even while the track cache retains the group.
`group::Producer` is `#[must_use]`, so a discarded `track.append_group(frame)?;` warns: finish the group, or hold the writer while it stays open.

### Frame writers own their group (#6111)

`group::Producer::create_frame` takes the writer by value and returns an owned `frame::Producer` with no lifetime.
`frame::Producer::finish` hands the group writer back, and `frame::Producer::group()` returns `&group::Producer` instead of a `group::Info` copy.
A frame the group refuses (closed, or past its size) aborts the group.

```rust
// Before
let mut frame = group.create_frame(info)?;
frame.write(payload)?;
frame.finish()?;
// After
let mut frame = group.create_frame(info)?;
frame.write(payload)?;
group = frame.finish()?;
```

A caller that holds the group behind `&mut` can write a whole frame with `write_frame` instead.

### Stopping a track, group, or frame carries no error ([#9550](https://github.com/moq-dev/moq/pull/9550), [#10112](https://github.com/moq-dev/moq/pull/10112), [#10616](https://github.com/moq-dev/moq/pull/10616))

`group::Producer::abort(err)` and `frame::Producer::abort(err)` are `abort()`, with no error and no `Result`. The group's readers end with `StreamError::Cancel`, and a reader still owed the group asks the track's `track::Requests` handler for it again, or reads it as not found once no handler is left. To give a group up for good, call `group::Producer::skip()` instead. A `group::Finished` has no `abort`: drop it, and the cache decides when to evict the group.

`track::Producer::abort_unused(err)`, which aborted a track nobody used and handed the producer back otherwise, is removed, and nothing replaces its conditional abort: a reader may join between an idle notification and the drop. Where delivery must continue uninterrupted, keep the producer and pause work while `demand()` reports it unwanted. Otherwise drop the producer, and delete the `Err(producer)` retry loop.

`track::Producer::abort(err)` is removed too: stop a track by dropping every `track::Producer` and `track::Finished` clone, including those moved into spawned tasks. To refuse a requested track with a code, refuse it before accepting: `request.reject(err)`.

Dropping the last `track::Producer` without a finish ends the track cleanly at its live edge while no reader wants it, where it used to abort with `Error::Dropped`.

While a reader still wants it, a track a `broadcast::Requests` handler handed out is asked for again through that handler; one created with `create_track` or `reserve_track` is not, so serve a track from `broadcast::Requests` if it should renew. Otherwise the reader reads `Error::Dropped`, or `Unroutable` once the broadcast closed. A relay reads `Dropped` as `StreamError::Internal` and asks the same source again, and reroutes only on `Unroutable`, so a per-track `abort(Error::Unroutable)` that sent relays to another route has no direct replacement. Closing the broadcast (`broadcast::Producer::close()`) still reroutes, but withdraws every track in it, so use it only to withdraw the whole broadcast.

A re-requested track accepted with an `Info` other than the one it was first accepted with aborts with `Error::MalformedTrack`.

### Creating a track whose name is taken returns `None` ([#9150](https://github.com/moq-dev/moq/pull/9150))

`broadcast::Producer::create_track` and `reserve_track` return `Option` instead of `Result`: `None` while a live track holds the name, where they failed with `Error::Duplicate`. `unique_track` returns its `track::Producer` directly.

```rust
// Before
let track = broadcast.create_track("video", info)?;
// After
let track = broadcast.create_track("video", info).ok_or(Error::Duplicate)?;
```

### Frames carry when they were created (#6249, [#9967](https://github.com/moq-dev/moq/pull/9967), [#10034](https://github.com/moq-dev/moq/pull/10034))

`frame::Frame` gains a public `created: moq_net::clock::Instant` field: when the frame was created in this node's cache, as its last byte landed. A struct literal must name it: write `Frame::new(timestamp, payload)`, which sets it to `Instant::ZERO`, or `Frame { timestamp, payload, created: Instant::ZERO }`. Writing a frame to a group stamps `created` and replaces whatever you set.
`group::Consumer::created()` returns when the group was created at this hop, before its first frame.

```rust
// Before
let frame = Frame { timestamp, payload };
// After
let frame = Frame::new(timestamp, payload);
```

### Datagrams are their own track kind, keyed by timestamp ([#7752](https://github.com/moq-dev/moq/pull/7752), [#9965](https://github.com/moq-dev/moq/pull/9965))

A stream track no longer carries datagrams. `track::Producer::{append_datagram, insert_datagram}` and `track::Subscriber/Ordered::{poll_recv_datagram, recv_datagram}` are removed; a datagram track is created and read through the broadcast, in a namespace apart from stream tracks.
A datagram has no sequence: `moq_net::Datagram { sequence, timestamp, payload }` is `moq_net::datagram::Datagram { timestamp, payload }`, built with `Datagram::new(timestamp, payload)` and keyed by its timestamp. Give each datagram of a track its own timestamp, and the same timestamp always the same payload. On a scale-less track pass `Timestamp::unscaled(key)`.

```rust
// Before
let mut track = broadcast.create_track("audio", info)?;
track.append_datagram(timestamp, payload)?;
let mut sub = consumer.track("audio")?.subscribe(None).await?;
let datagram = sub.recv_datagram().await?;
// After
let mut audio = broadcast
	.create_datagrams("audio", datagram::Info::default().with_timescale(scale))
	.expect("no live datagram track holds the name");
audio.write(Datagram::new(timestamp, payload))?;
let mut reader = consumer.datagrams("audio")?;
let datagram = reader.recv().await?;
```

`create_datagrams` returns `None` while a live datagram track holds the name. A `datagram::Consumer` is live from when it is created, has a priority (`set_priority`) and no ranges, and ends with `Ok(None)` on the producer's `finish`. A `broadcast::Requests` handler serves requested datagram tracks through `Requests::datagrams()`. Stats count a datagram in `datagrams` and `bytes` only, not as a group, and `stats::Content` has no `datagrams`.
Over moq-transport a datagram's Group ID is its timestamp's value and its Object ID is zero; stream and datagram consumers of one name keep only their own kind. A broadcast holding both kinds of one name answers a moq-transport SUBSCRIBE with the stream track alone, so give the datagram track its own name when moq-transport readers need both.

### Priorities are signed, with 0 unset (#6142)

`track::Info::priority`, `track::Range::priority`, `group::Fetch::priority`, and `track::FillGroups::priority()` (was `group::Request::priority()`) are `i8`, higher first, and 0 is the unset midpoint.
The track's default was 127, the midpoint, and the subscription's was 0, the least urgent; both are 0 now.
To keep a value's moq-lite byte, subtract 128 from it: 255 becomes 127, 128 becomes 0, and 0 becomes -128.
The publisher's `Info::priority` breaks ties between subscriptions at one subscriber priority.

On the wire, moq-lite carries `priority + 128` and moq-transport `127 - priority`, so an unset priority goes out as 128 on moq-lite (was 127) and 127 on moq-transport (was 128), and an absent moq-transport priority reads as 0.

### Authored tracks keep no history by default ([#4242](https://github.com/moq-dev/moq/pull/4242), [#7729](https://github.com/moq-dev/moq/pull/7729), [#10607](https://github.com/moq-dev/moq/pull/10607))

`track::Info::max_age` is `Option<Duration>`, `None` meaning no publisher limit, and `track::Info::default()` sets it to `Some(Duration::ZERO)` instead of `DEFAULT_MAX_AGE` (5 s): a superseded group is stale as soon as its successor arrives, so readers get only the live edge; the newest group never goes stale. A bounded range, or a moq-transport SUBSCRIBE or FETCH with an end, gets `Old` for a superseded group past the max age, as `fetch_group` does.
`track::DEFAULT_MAX_AGE` and `origin::Config::default_max_age` are gone. A track whose readers want history keeps a window explicitly before it is created, such as `with_max_age(Duration::from_secs(5))` for the old default or `hang::container::MAX_AGE` for media, or unlimited history with `with_max_age(None)`.
A relay or cache bounds what it keeps with its own pool, not the publisher's default.
Readers asking for history ask with a history range (`Start::Oldest` or `Start::Time`), or a `Start::Live` range whose `max` covers it.
The wire is unchanged: a track received without a max age reads `None`, no limit.

```rust
// Before: 5 s of history by default
track::Info::default();
// After: the same, stated explicitly
track::Info::default().with_max_age(Duration::from_secs(5));
```

### A group has no size cap; a reader behind its shed front gets `Evicted` ([#6993](https://github.com/moq-dev/moq/pull/6993))

A group copy keeps its newest 32 MiB, less under cache pressure, and sheds whole frames from its front to stay there, instead of aborting the group with `GroupTooLarge` once it passes a size limit.
A reader that reaches a shed frame gets `StreamError::Evicted`, unless the track's `track::Requests` handler serves it a flight; treat it as the loss of that group.
`GroupTooLarge` remains only for a write that shedding cannot make room for, and a frame declaring more than 32 MiB is `FrameTooLarge`.
`group::MAX_GROUP_FRAMES` and `group::MAX_CACHE_BYTES` are removed; keep your own limit if you used them.

### Group batch operations are crate-private ([#7874](https://github.com/moq-dev/moq/pull/7874))

`group::Consumer::{read_frames, poll_read_frames, keep_alive}`, `frame::Buffer`, and `group::Producer::write_frames` are gone. Replace batch reads with repeated `read_frame` or `poll_read_frame` calls, or read a frame in chunks with `next_frame` (`poll_next_frame`), and batch writes with repeated `write_frame` calls. Those reads refresh cache access.

### A frameless group is not the live edge (#6111)

Every group reaches readers as soon as it is created, but the live edge, `largest()`, and the judgment of whether a group was succeeded count a group only once its first frame opens or it finishes.
A group followed by a frameless one is judged against the next group that has a frame.

### Track demand reports whether the track is wanted ([#5930](https://github.com/moq-dev/moq/pull/5930), [#9054](https://github.com/moq-dev/moq/pull/9054))

`track::Demand::used`, `unused`, `is_used`, `poll_used`, and `poll_unused` are gone.
`wanted()` returns `true` while anyone consumes the track: a subscription, query, or fetch, or a group one of them handed out that a reader has not finished.
`wanted_changed().await` (or `poll_wanted_changed`) returns it at once on the first call, then on each change, and errors once the track closes. A clone of a `Demand` watches on its own.

```rust
// Before
demand.used().await?;
demand.unused().await?;
// After
while !demand.wanted_changed().await? {}
while demand.wanted_changed().await? {}
```

To open a group when a reader needs one (a track's first group, or a fresh one for a live joiner), await `demand.refresh()` (or `poll_refresh`) and open a group, a keyframe or a snapshot, each time it is ready.
`track::Info::refresh` is a `track::Refresh` that opts a track in: `with_refresh(Refresh::default().with_ratio(n))` asks for a new group once a joiner's deltas outweigh `n` times the first frame, and `with_interval(d)` lets readers ask for one at most every `d`. The default asks for nothing past the first group.
Readers ask with `Subscriber::refresh()`, `Ordered::refresh()`, or `Control::refresh()`, each returning a `track::Refreshing` that resolves once the request is sent.

### Demand is read through `demand()` ([#4708](https://github.com/moq-dev/moq/pull/4708), [#7036](https://github.com/moq-dev/moq/pull/7036))

`track::Producer`'s `is_used`, `used`, `unused`, and `poll_unused`, `group::Producer`'s `used` and `unused`, and `bandwidth::Producer`'s `is_used`, `used`, `unused`, `poll_used`, and `poll_unused` moved to the handle each producer's `demand()` returns.
`wanted()` replaces `is_used()`, and a loop over `wanted_changed()` (or `poll_wanted_changed`), which returns the new value on each change and errors once the producer closes, replaces `used()` and `unused()`.
`track::Request` and `track::Requests` watch demand through their own `demand()` the same way.
`bandwidth::Producer::{abort, closed}` are gone: drop the last producer to close it.

```rust
// Before
track.used().await?;
track.unused().await?;
// After
let mut demand = track.demand();
while !demand.wanted_changed().await? {}
while demand.wanted_changed().await? {}
```

### `broadcast::Demand` reads like `track::Demand`

Replace `is_used()` with `wanted()`, and `used()`, `unused()`, `poll_used`, and `poll_unused` with a loop over `wanted_changed()` (or `poll_wanted_changed`), which returns the new value each time it changes and errors once the broadcast closes.
`broadcast::Consumer::demand()` is gone: call `demand()` on the broadcast's `Producer`.
A group a subscription or fetch handed out keeps its track wanted until the group finishes and a reader reads its end: until then `track::Demand::wanted` stays `true`. Drop the group, or read it to its end, to let the demand go.

### A track's request handler serves runs of missed groups ([#6171](https://github.com/moq-dev/moq/pull/6171), [#8017](https://github.com/moq-dev/moq/pull/8017), [#9228](https://github.com/moq-dev/moq/pull/9228), [#10616](https://github.com/moq-dev/moq/pull/10616))

`track::Dynamic::requested_group()`, which yielded one `group::Request` per missed group, is `track::Requests::requested_fill()`, which yields a `track::FillGroups`: a run of group keys readers miss, from `start()` (group and frame) to the exclusive `end()`. `group::Request` is gone.
Serve a fill one group at a time: `accept(key, info)` inserts that group and returns `Result<Option<group::Producer>>` (`None` if it was already answered or cached), `drop_groups(range)` says the source no longer has those groups, and `refuse_groups(range, err)` fails the readers waiting now without recording a loss. `priority()` and `order()` follow the readers as they change, and `frame_start(key)` replaces `group::Request::frame_start()`.
Loop on `while let Some(key) = fill.wanted_changed().await`, which yields the next group once the one served before reached a reader, so a handler writes at its fastest reader's pace and a bounded cache never evicts a group before it is read. `wanted()` names the next group owed without waiting. Serve the fills you take concurrently, since each waits on its own readers, and don't block that loop on `group::Producer::ready`: a reader reading in another order picks a group up but reads none of it until its older groups arrive. Dropping a fill names what is left dropped while a reader still waits.

`requested_fill()` returns `Result<Option<FillGroups>>`: `None` once the track's last producer dropped, finished or not, and the error only for a session reset. A handler never keeps its track open, so its loop ends with the track.

```rust
// Before
while let Ok(request) = dynamic.requested_group().await {
    let group = request.accept(None)?;
    serve(request.sequence(), group);
}
// After
while let Ok(Some(mut fill)) = requests.requested_fill().await {
    spawn(async move {
        while let Some(key) = fill.wanted_changed().await {
            match fill.accept(key, None) {
                Ok(Some(group)) => serve(key, group),
                Ok(None) => {}
                Err(_) => fill.drop_groups(key..key + 1),
            }
        }
    });
}
```

### Readers at a shed frame ask a `track::Requests` handler for a flight ([#7944](https://github.com/moq-dev/moq/pull/7944))

A reader that reaches a frame its group copy shed no longer gets `Evicted` when the track has a live `track::Requests` handle: the handler receives a `track::FillGroups` of that one group from that frame (`FillGroups::start`), or from frame 0 on a compressed track, even though the group is still cached and live.
Accept it as usual and write from that frame, waiting on `group::Producer::ready` so its readers pace it, and stop once `FillGroups::is_wanted(key)` is false and the group's `demand()` has no reader: they left it for the live copy.
A handler that cannot serve old frames refuses the fill (`FillGroups::refuse_groups`, or dropping it), and the reader gets `Evicted`. A track without a handler is unchanged.

### `Fetch` and groups start at a group's first frame ([#6465](https://github.com/moq-dev/moq/pull/6465))

A group is the unit of decodability, so nothing public starts one partway: `group::Fetch::frame_start` and `with_frame_start` and `group::Producer::start_at` are gone. Fetch the whole group and skip frames locally with `group::Consumer::with_range(n..)`. A handler that serves a peer's partial request reads where to start from `FillGroups::frame_start(key)`, and `FillGroups::accept` starts the group there.

### Subscriptions are ranges, each with its own start, priority, and order ([#5732](https://github.com/moq-dev/moq/pull/5732), [#9316](https://github.com/moq-dev/moq/pull/9316), [#9409](https://github.com/moq-dev/moq/pull/9409), [#9719](https://github.com/moq-dev/moq/pull/9719), [#10682](https://github.com/moq-dev/moq/pull/10682))

`track::Subscription` holds `ranges: Vec<track::Range>`. Its `priority`, `max_age`, `start`, and `end` fields and its `with_priority`, `with_max_age`, `with_start`, `with_end`, and `with_groups` builders are gone: build one with `Subscription::default().with_ranges([...])`.

A `track::Range { start, end, priority, order }` starts at a `track::Start`:

- `Start::Oldest`: every group the publisher still holds.
- `Start::Time(t)`: the group containing time `t`.
- `Start::Live { min, max }`: a join `min` behind the live edge, whose groups go stale once `max` behind it. `None` is no limit for either. `Start::LATEST` is `Live { min: Some(ZERO), max: Some(ZERO) }`.

`end` includes the group containing that time, or `None` follows the live edge. Both bounds are times in the track's timescale, since a group is keyed by its start (see "Groups are keyed by their start and created from their first frame"); on a scale-less track they are bare group keys. A range starts and ends at whole groups, so a frame position no longer bounds a subscription.
Only a `Live` range's groups go stale. `Oldest` and `Time` ranges are history, delivered whole within the publisher's `max_age`.

`Range` and `Start` are `#[non_exhaustive]`: build a range with `Range::from(start)` and its `with_end`, `with_priority`, and `with_order` builders, and match `Start` with a wildcard arm.

| Before | After |
| --- | --- |
| `Subscription::default()` | unchanged: one `Range::from(Start::LATEST)` |
| `.with_max_age(d)` | `.with_ranges([Range::from(Start::Live { min: None, max: Some(d) })])` |
| `.with_groups(a..)` or `.with_start(Position::group(a))` | `.with_ranges([Range::from(Start::Time(a))])` |
| `.with_groups(a..=b)`, or `.with_start(Position::group(a)).with_end(Position::group(b + 1))` | `.with_ranges([Range::from(Start::Time(a)).with_end(b)])` |
| `.with_priority(p)` | `.with_priority(p)` on each `Range`, an `i8` (see "Priorities are signed") |
| `subscription.max_age` | the `max` of each `Start::Live` range |

A `Start::Time` or `Start::Oldest` range is a history floor whose groups never go stale. To keep a live subscription's age budget above a floor, use a `Start::Live` range (with any `with_end`) and skip groups below the floor in your read loop.

Here `a` and `b` are group starts. `Range::ALL` is every held group following the live edge; `Range::default()` is `Range::from(Start::LATEST)`.
`Range::order` (`track::Order::Descending`, newest first, by default, or `Ascending`) picks which pending group goes out first and the order `recv_group` hands them out in (see "A backlog is read newest first").
To change a subscription, `update` it with new ranges; changing only a live join's `max`, or a range's priority or order, keeps where it joined.
moq-lite before 07 and moq-transport still carry one priority, order, and max age per subscription: the highest priority any range asks (newest first if any range at it does), and no max age while a history range is asked, otherwise the widest `max`.

### `set_groups` and `set_frames` are gone ([#6138](https://github.com/moq-dev/moq/pull/6138), [#10682](https://github.com/moq-dev/moq/pull/10682))

`group::Consumer::set_frames` is the consuming `group::Consumer::with_range(range) -> Self`: rebind the reader. Both bounds assign: an omitted start is frame 0.

`track::Subscriber::set_groups` and `track::Ordered::set_groups` have no replacement: nothing public narrows a reader in place. To skip groups below a floor, filter `group.start` in the read loop, which keeps the subscription's live range and age budget; set the subscription's ranges with `update` only to change what is requested, such as asking for history.

```rust
// Before
subscriber.set_groups(5..);
// After
while let Some(group) = subscriber.recv_group().await? {
    if group.start < 5 {
        continue;
    }
    // ...
}
```

### A backlog is read newest first ([#9529](https://github.com/moq-dev/moq/pull/9529))

`track::Subscriber::recv_group` (and `poll_recv_group`) holding several groups, such as a backlog or a replayed cache, returns them in its range's `Order`, newest first by default (`Order::Descending`), where it returned them in arrival order. A reader that keeps up sees no change. To read oldest first, set `order: Order::Ascending` on the range (`Range::with_order(Order::Ascending)`), or read in key order with `ordered()`.
A moq-lite publisher sends held groups in the subscriber's order; lite-06 cannot carry ascending, so a lite-06 subscriber gets them newest first.

### Superseded groups age by wall clock too (#5548)

A superseded group is stale once its successor arrived a `Start::Live` range's `max` ago, as well as by media time.
Untimed tracks are no longer exempt: with the default subscription (`Start::LATEST`), an untimed subscriber starts at the latest group and skips each superseded one.
Give it a budget to replay or tolerate reordering, or read history from `Start::Oldest` or `Start::Time`, whose groups never go stale.

```rust
let live = track::Range::from(track::Start::Live { min: None, max: Some(Duration::from_secs(1)) });
let sub = track::Subscription::default().with_ranges([live]);
```

### Ranges filter each subscriber's reads (#5929)

A `track::Subscriber` reads only the groups its own `Subscription::ranges` cover, resolved again whenever `update` replaces them; before, they only set where its reads started.
A reader that relied on groups another subscriber asked for must widen its own ranges.

### A bounded subscription ends once its ranges are read

When every one of a subscription's `ranges` has an end, `track::Subscriber::recv_group` and `track::Ordered::next_group` return `None` once each group in them was handed out, dropped, skipped as stale, or given up as unfillable, instead of waiting for an update to widen the ranges.
This holds for a track read through an origin's routes, such as a remote broadcast's, too: it ends once no route it left may still deliver a group in range.

A reader that wants to widen its ranges later keeps one open (`end: None`).

A group another reader's fetch or fill cached is handed to every subscriber whose ranges hold it, not only fetches.
A local track's gap is never timed out: a reader waits at it until the producer says it will not fill it (`skip_groups`, `drop_groups`, an `append_group` past it, or `finish_at`), a `requests()` handler fills it, or a live range's `max` makes it stale. A copy received over moq-lite before 07 or moq-transport, whose wire never names every group, waits for a missing group as long as the readers' widest live `max`, bounded by the track's max age, or one second when neither bounds it.
Over moq-transport, a subscription to a copy the session holds no upstream subscription for, such as one only fetched so far, whose ranges all end below the publisher's reported Largest Object, is served by FETCH without subscribing upstream. Each missing group is asked at once and a refusal is final, since nothing else would deliver it.
A first request whose ranges all have a `Start::Time` start and an end asks TRACK\_STATUS before it subscribes, so one wholly below the Largest Object is served the same way. Since moq-transport publishers here answer only a one-group FETCH, such a read of a run of missing groups from one of them is refused and names the run dropped; keep a range that reaches the Largest Object to have it subscribed instead.
A cached group missing its first frames, such as one a relay joined midway, is handed to a bounded subscription only once a fill answered it from its first frame, and is given up when none can, rather than read as `Error::Lagged`.

### Track readers follow `largest()` instead of reading `latest()` (#5725)

`latest()` on `track::{Producer, Consumer, Subscriber, Ordered}` is gone.
On a reader, await `largest()` and read `.group` where you used the sequence: it streams the newest location, the current one at once and then each newer one, and `None` once the track ends. A new group or datagram raises it at frame 0 before any frame lands, and it can name a frame the publisher reported before its group arrives.
On a `track::Producer`, `largest()` is a getter that returns the edge now, `None` before any group.
Every reader's `largest()` waits while a relay's copy is idle and reports once its new upstream subscription is live, rather than the largest an ended feed left; cached groups are still served meanwhile. It reports only upstream state: the cache never stands in for it.

### A dropped or cut group ends its reader with an error (#6143)

A group the publisher cut or dropped after a `track::Subscriber` saw it is handed out, and reading it fails with an error; before, it was skipped or ended cleanly.
A group already held fails the same way when the drop lands, even while its stream is still arriving.
Treat a failed group read as the loss of that group and keep reading the track, rather than ending the subscription.

### An expired group fails with `Old` even when drained (#5944)

A reader parked at the end of an unfinished group whose budget gives up gets `StreamError::Old`, even after reading every frame, where it used to end cleanly.
`group::Consumer::finished` reports the same error.
Handle it like any other skipped group.

### Sessions box their transport (#6176)

`Driver` and `server::Handshake` lose their transport type parameter: write `moq_net::Driver` and `moq_net::server::Handshake`.
`Client::connect_lite`, `Server::accept_lite`, and `Server::accept_request_lite` are gone; call `connect`, `accept`, or `handshake` (was `accept_request`), which accept every ALPN.
Every session takes a `transport::poll::Boxable` transport: the session, its streams, send groups, and errors are `Send + Sync`.
A `!Send` transport wraps itself in a type that checks the thread on use, such as `moq_uring::transport::Local`.
`Client::connect` returns `impl Future`, and `Server::handshake` a `server::Accept`, so call them as before with `.await`.

### A server bounds each accept with one deadline ([#8003](https://github.com/moq-dev/moq/pull/8003), [#8959](https://github.com/moq-dev/moq/pull/8959))

`Server` bounds each accept, from SETUP through the caller's admission and, on moq-lite 01/02, the SETUP reply, closing a connection that overruns it with `Error::Timeout`'s code. The default is `server::DEFAULT_TIMEOUT` (30 s), where release waited forever: call `Server::with_timeout(None)` to keep that.
`Server::accept_request` is `Server::handshake`, returning a `server::Accept`: `.await` it as before, or `poll` it. A caller that runs a transport handshake first computes `Server::deadline(arrived)`, bounds that handshake by it, and passes it on with `Accept::with_deadline`.
Race your admission decision against `Handshake::expired()` (or `poll_expired`), which refuses the session with the timeout once the deadline passes; `Handshake::ok` past the deadline fails with `Error::Timeout`.

### `Version` is opaque, and `Versions::all()` is `Versions::default()` ([#6483](https://github.com/moq-dev/moq/pull/6483), [#8266](https://github.com/moq-dev/moq/pull/8266), [#8959](https://github.com/moq-dev/moq/pull/8959), [#9969](https://github.com/moq-dev/moq/pull/9969))

`Version` is a struct: `Version::Lite(_)` and `Version::Ietf(_)` are gone. Replace `matches!(v, Version::Lite(_))` with `v.is_lite()`, `is_ietf()` with `!is_lite()`, and a check for one draft with `v.as_str()` (not `v.alpn()`: lite-01 and lite-02 share an ALPN).
`Version::{names, from_alpn, code, from_code, uses_setup_negotiation}` are gone. List versions with `Version::ALL` or `Versions::default().iter()`, parse a name such as `"moq-lite-07"` with `str::parse::<Version>()`, and compare `alpn()` yourself. Lite-01 and lite-02 negotiate the version in SETUP; every other version negotiates it through ALPN.
`Versions::all()` is `Versions::default()`, which now offers moq-lite-07 first.

### moq-transport drafts 14 through 17, 19, and 21 are removed ([#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))

The `moq-transport-14` through `-17`, `-19`, and `-21` versions no longer parse, their ALPNs are neither offered nor accepted, and a peer offering only those versions, by ALPN or in the moql SETUP, fails the handshake.
Peers must speak moq-transport draft 18, 20, or 22, or moq-lite. `Versions::default()` offers those and moq-lite 01 through 07; `moq-transport-23` is opt-in, named explicitly.
The moql SETUP (no ALPN, or `moql`) negotiates only moq-lite versions.

### GOAWAY is sent with `Session::goaway` ([#8954](https://github.com/moq-dev/moq/pull/8954))

`Session::drain()` and `goaway::Producer` are removed: replace `session.drain().send(goaway)?` with `session.goaway(goaway)?`.
`goaway::Goaway::with_timeout` takes `Option<Duration>`: `with_timeout(d)` is `with_timeout(Some(d))`, and a former `with_timeout(Duration::ZERO)`, which meant no deadline, is `with_timeout(None)`, since `Some(Duration::ZERO)` now closes at once.
`goaway::Consumer::{peek, recv}` are gone: poll it, `goaway.poll(&kio::Waiter::noop())` to peek or `kio::wait(|waiter| goaway.poll(waiter)).await` to wait.

### `Client::with_url` replaces `with_path` and `with_authority`

Pass the URL you dial: `Client::new().with_url(url)` instead of `.with_path(path).with_authority(authority)`.
The client derives what SETUP carries from it and from the transport's `address()`: the path and query when SETUP carries the target, plus the authority for `moqt://`, and nothing when the transport's own URI does.
A `unix://` URL names its target in its `?path=` query.
`Client::with_origin(origin)` and `Server::with_origin(origin)` are gone: call `with_publisher(&origin).with_subscriber(origin)`.

### Names say one thing ([#6751](https://github.com/moq-dev/moq/pull/6751))

Rename these, which kept their behavior:

| Before | After |
|---|---|
| `track::Consumer::query()`, `track::Querying` | `track::Consumer::info()`, `track::Resolving` |
| `bandwidth::Reservation::consumer()` | `bandwidth::Reservation::consume()` |
| `bandwidth::Reservation::peek()` | `bandwidth::Reservation::rate()` |
| `stats::Control` | `stats::Message` |
| `stats::Bytes` | `stats::Totals` |

### Sessions cap peer requests (#4820)

A peer past the session's announce bound loses the session with `TooManyRequests`.
Stream credit bounds its subscriptions and FETCHes.
Raise the bound for a large relay mesh.

```rust
let mut limits = session::Limits::default();
limits.announces = 1_000_000;
let client = Client::new().with_limits(limits);
```

### Receive estimates come from `Session::recv_bandwidth` (#5777)

`session::Stats` no longer carries a receive estimate (`estimated_recv_rate`).
Hold the consumer `Session::recv_bandwidth` returns to request PROBE, read it with `peek()` or wait with `changed()`, and drop it to stop.

```rust
let bandwidth = session.recv_bandwidth();
let rate = bandwidth.as_ref().and_then(|b| b.peek());
```

### An idle reservation reads the share it would get

`bandwidth::Reservation::rate()` and its `consume()` report the slice the track would get back while nothing subscribes to it, instead of `None`; it still claims nothing from the other tracks.
`None` now means only that the connection has no estimate or the reservation is gone.
A sender that relied on `None` to hold its rate while unwatched should check its track's demand instead.

### Exports without a consumer are gone

These had no caller outside tests; replace them as follows.

- `stats::Handle::{parent, tier}`, `stats::Registry::exclude`, `stats::Traffic::{is_announced, total_bytes}`, `stats::Tier::is_default`: read the public fields, such as `announces_started > announces_ended` or `tier.label().is_empty()`.
- `frame::Buffer::{is_full, filled_mut}`: gone with `frame::Buffer` (see "Group batch operations are crate-private").
- `Path::next_part`: use `Path::parts`.
- `setup::Token::CAT`: compare `kind` with `1`.

### moq-transport subscriptions honor explicit starts ([#7883](https://github.com/moq-dev/moq/pull/7883))

IETF subscribers and publishers honor an explicit start on every supported draft, keeping a prefix written before the answer arrived; a draft-18 publisher used to ignore it.
A start at the oldest group is a filterless SUBSCRIBE on every draft, and the groups below the answer's Largest Object come from one range FETCH.
A SUBSCRIBE that omits the filter still joins live, so third-party readers and relay caches see no change. No API change.

### IETF whole-group FETCH answers name the requested group ([#6199](https://github.com/moq-dev/moq/issues/6199))

On moq-transport draft 18, a whole-group `FETCH_OK` names `{g, 0}` instead of `{g+1, 0}`.
Readers accept both forms and set End Of Track to the sequence after the fetched group.
An older moq-net reader can reject the new answer; upgrade it before pairing it with a new publisher, or use draft 22, whose inclusive End Location is unchanged.
No Rust API changes.

### A legacy announcement set fits one segment ([#7624](https://github.com/moq-dev/moq/pull/7624))

lite-01/02 `ANNOUNCE_INIT` is capped at 1 MiB less its 16 bytes of prefixes, down from 64 MiB, on both ends: an origin whose initial set exceeds it fails the announce request, and a peer that sends one is refused. Serve such an origin over lite-03 or later, which announces one broadcast per message.

### moq-net owns its transport traits ([#4709](https://github.com/moq-dev/moq/pull/4709), [#7042](https://github.com/moq-dev/moq/pull/7042))

`moq_net::web_transport_trait` is gone.
`transport::poll::{Session, SendStream, RecvStream}` carry their own `poll_*` methods, `transport::Error`, and `transport::Metrics`, and `Error::from_transport` takes a `transport::Error`. `metrics()` defaults to reporting nothing, and a transport reports bytes moved through the `transport::Wire` it returns from `wire()`.
Every `Session` method takes `&self`, and every poll takes a `&kio::Waiter` in place of a `&mut Context`: register the caller's waiter directly instead of holding a `kio::Park` per handle (a backend that keeps one waker per handle can poll through a `kio::Bridge`). `SendStream::poll_closed` takes `&self`.
A session is no longer `Clone`: to share one you also hand to a `Client` or `Server`, wrap it in `Arc`, which implements `Session`.
A custom transport implements these traits and reports `address()`: `transport::Address::Uri` when its handshake carries the request URI, or `Setup` when SETUP carries it.

```rust
impl moq_net::transport::poll::Session for MySession {
	fn address(&self) -> moq_net::transport::Address {
		moq_net::transport::Address::Uri
	}
	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>> {
		self.inner.poll_accept_uni(waiter)
	}
	// poll_accept_bi, poll_open_uni, ...
}
```

### Receive streams are read through leases ([#5878](https://github.com/moq-dev/moq/pull/5878))

`transport::poll::RecvStream` has `poll_lease(waiter, want)`, `set_priority`, and `stop`, plus the provided `poll_reset`, `poll_read_chunk`, and `read_chunk`.
`poll_read`, `poll_read_buf`, `poll_closed`, `read`, `read_buf`, `closed`, `Read`, `ReadBuf`, and `RecvClosed` are gone.
A lease borrows the stream's unreleased bytes as a `bytes::Buf`: reading moves past bytes for good, but they keep their flow-control credit until `Lease::release()`.
Bytes not read stay for the next lease, `Lease::chunks()` peeks without reading, and `is_fin` replaces `closed`.
A transport that can only hand out chunks implements `transport::poll::Chunks` (`poll_read_chunk` and `stop`) and wraps each stream in `transport::poll::Buffered`.
`poll_reset` completes when the peer resets the stream, the connection closes, or the receiver evicts the stream to free a stuck window: a leasing transport must report the eviction there, since a paused group stream is watched only through it.

```rust
// Before
let n = stream.read(&mut buf).await?;
// After: the next chunk of at most `buf.len()` bytes, `None` at the end
let chunk = stream.read_chunk(buf.len()).await?;
```

`transport::CloseKind` gained `Evicted`, which `Error::from_transport` maps to `StreamError::Evicted`.
`transport::Metrics` gained `streams_evicted()`, and `session::Stats` the matching `streams_evicted` field.

### Custom transports open and send with `SendOptions` (#5770, #5872)

`transport::poll::Session::send_datagram` replaces `poll_send_datagram`.
It takes the payload as `Bytes` and a `SendOptions { group, priority }`, and never blocks.
`poll_open_uni` and `poll_open_bi` take the `SendOptions` the new stream starts with, as do the `open_uni` and `open_bi` helpers.
`SendOptions::default()` is ungrouped at priority 0.

```rust
fn poll_open_uni(
	&self,
	waiter: &kio::Waiter,
	options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
) -> Poll<Result<Self::SendStream, Self::Error>> { ... }

fn send_datagram(
	&self,
	payload: Bytes,
	options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
) -> Result<(), Self::Error> { ... }
```

### Custom transports declare send groups (#5711)

A `transport::poll::SendStream` declares `type Group` (`Ungrouped` when the transport has none) and implements `set_group`, and `set_priority` takes an `i64`.
A `transport::poll::Session` implements `send_group`, returning `None` without groups.

```rust
type Group = Ungrouped;
fn set_priority(&mut self, priority: i64) { ... }
fn set_group(&mut self, group: &Ungrouped) { match *group {} }
// and on the Session
fn send_group(&self, _priority: i64) -> Option<Ungrouped> { None }
```

### Custom send streams mint offsets and reset at one ([#8739](https://github.com/moq-dev/moq/pull/8739), [#8845](https://github.com/moq-dev/moq/pull/8845), [#9565](https://github.com/moq-dev/moq/pull/9565))

A `transport::poll::SendStream` implementation declares `type Offset` and implements `offset()`, the position just past every byte written, and the required `reset_at(&offset, code)`: deliver every byte before `offset`, then reset (RESET\_STREAM\_AT), or hold a plain reset until those bytes are acknowledged. A transport that can do neither still keeps the bytes before `offset`: calling `reset` instead loses a moq-lite-07 group's header.
`poll_acked(waiter, &offset)` reports when those bytes reached the peer; its default, for a transport that cannot see acknowledgments, is ready at once.
A `transport::poll::Session` whose `reset_at` survives to the peer's reader (raw QUIC with RESET\_STREAM\_AT negotiated) returns `true` from `reliable_reset`, which defaults to `false`. A wrapper around another transport forwards both.
`Boxable` also requires `Offset: Send + Sync`.

```rust
type Offset = u64; // bytes written so far
fn offset(&self) -> u64 { self.written }
// Deliver every byte before `offset`, then reset: never a plain `reset` that drops them.
fn reset_at(&mut self, offset: &u64, code: u32) { ... }
```

### Session stats are keyed by label ([#5731](https://github.com/moq-dev/moq/pull/5731), [#8266](https://github.com/moq-dev/moq/pull/8266), [#9384](https://github.com/moq-dev/moq/pull/9384))

`stats::Handle::session` takes a `stats::SessionInfo` naming the session's stats label where it took the auth root; add `.with_root(root)` to keep the root it is scoped to. Pass the empty path as the label for a session without one.
`Session::set_tier(tier)` is `Session::retag(tier, label)`, which also moves the session to a new label; its root stays.
A registry reports one `SessionEntry` per tier, root, and label: `label` is new beside `root`.
The stats tracks key presence by label too: `[<tier>/]sessions.json` entries are keyed by label, and presence is `<label>/presence.json`.

```rust
// Before
let session = handle.session(&root);
session.set_tier(tier);
// After
let session = handle.session(SessionInfo::new(label.clone()).with_root(root));
session.retag(tier, label);
```

### Stats reports take the time, and tiers name no track ([#6428](https://github.com/moq-dev/moq/pull/6428), [#8266](https://github.com/moq-dev/moq/pull/8266))

`stats::Registry::report(&mut report)` is `report(&mut report, now)`, with `now` usually `moq_net::clock::Instant::now()`.
`stats::Tier::track_name` is removed: name stats tracks with moq-stats' `presence_track`, `prefix_track`, and `bucket_track`.

### Egress counts what the peer received ([#8660](https://github.com/moq-dev/moq/pull/8660), [#8845](https://github.com/moq-dev/moq/pull/8845))

A session's egress `bytes` and `frames` stats count payload once the transport reports it acknowledged (or, over qmux's TCP, taken by the link), not when the stream accepted it, so a reset or lost session no longer counts what it discarded. Egress datagrams count once the transport accepts them. In-process readers still count on read.

### Stats frames drop the legacy counter names ([#8922](https://github.com/moq-dev/moq/pull/8922))

A stats frame no longer writes the duplicate `announced`, `announced_closed`, `broadcasts`, `broadcasts_closed`, `subscriptions`, `subscriptions_closed`, `sessions`, and `sessions_closed` fields, and `stats::Traffic` and `stats::Presence` no longer read them.
A reader of the old names reads `announces_started` / `announces_ended`, `broadcasts_started` / `broadcasts_ended`, `subscriptions_started` / `subscriptions_ended`, and `sessions_started` / `sessions_ended`. Release already writes both, so a new reader reads an old relay.

### `cache::Pool::gc` is `poll`, and takes a waiter

Call `pool.poll(now, &waiter)` where you called `pool.gc(now)`, and call it again when the waiter wakes, since a parked read can arm an earlier deadline than the one returned.

### Retired packages

#### moq-pattern is retired: use `moq_net::{Prefix, Prefixes}` ([#9251](https://github.com/moq-dev/moq/pull/9251), [#9800](https://github.com/moq-dev/moq/pull/9800))

moq-pattern 0.1 is the last release. Wildcards never crossed the wire, so grants, scopes, and stats exclusions are path prefixes: drop the `moq-pattern` dependency and import `moq_net::{Prefix, Prefixes, InvalidPrefix}` (also `moq_net::path::{Prefix, Prefixes, parts, unescape}`).

| moq-pattern 0.1 | moq-net 0.22 |
| --- | --- |
| `Pattern::subtree("foo")?` | `"foo".parse::<Prefix>()?` |
| `Pattern::all()` | `Prefix::all()`, or `Prefixes::all()` for the set |
| `Patterns::from(pattern)`, `Patterns::new()`, `insert`, `matches`, `covers`, `rooted`, `iter` | the same on `Prefixes` |
| `Pattern::matches(path)`, `rooted(root)` | the same on `Prefix` |
| `Pattern::rebase(root)` (`Patterns`) | `Prefix::rebase(root)` (`Option<Prefix>`), or `Prefixes::rebase(root)` |
| `Pattern::intersect` / `Patterns::intersect` (`Result<Patterns, IntersectionError>`) | `Prefixes::intersect` (`Prefixes`, infallible) |
| `Pattern::literal(path)` | none: a prefix covers a path and everything beneath it; compare paths, or filter `announce.prefix` |
| `Pattern::captures`, `Segment`, `Specificity`, `has_globstar`, `IntersectionError`, `InvalidPattern` | none |

A prefix is spelled like a path, with no leading, trailing, or doubled `/`, at most 32 segments, and a `\` escaping `\` or `/`. Parsing or deserializing one holding a `*` fails with `InvalidPrefix::Wildcard`, so serialized patterns such as `["live/**"]` must be rewritten as `["live"]` (`**` alone is the empty prefix `""`). A shape a prefix cannot express (`*/camera`, `cam-*.hang`) has no replacement. To list or discover, scope to the enclosing prefix and filter paths yourself. To grant, list each authorized prefix: an enclosing prefix grants requests and publishing on its whole subtree, which filtering announcements does not narrow.
moq-auth still reads `foo/**` and `**` in tokens and grants as their prefixes; see its guide.

#### moq-flate is retired ([#7046](https://github.com/moq-dev/moq/pull/7046))

moq-flate 0.2 is the last release: compression is a property of a moq-net track.
Where you ran a track's frames through `moq_flate::Encoder` and `Decoder` yourself, create the track with `moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate)` and write and read plain payloads. moq-net compresses each group on the wire as one DEFLATE stream (draft-lcurley-moq-flate) and hands every reader inflated frames, including readers on sessions that do not negotiate compression.
Readers no longer inflate, so frames a publisher compressed itself read as compressed bytes: move a track's publisher and readers together, or publish under a new track name.
moq-net exposes no standalone codec; to compress outside a track, depend on a DEFLATE crate such as `flate2` and sync-flush each frame.

#### moq-binary is retired ([#7046](https://github.com/moq-dev/moq/pull/7046))

moq-binary 0.1 is the last release: an opaque payload is an ordinary moq-net track. Create it with `moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)` (or leave it scale-less), adding `.with_compression(moq_net::track::Compression::Deflate)` where you set `Compression::Deflate`.

- `snapshot::Producer::update(payload)`: `track.write_frame(moq_net::frame::Frame::new(at, payload))?`, one group per value.
- `stream::Producer::append(payload)`: open the log's one group with `let mut group = track.append_group(Frame::new(at, first))?`, add each later payload with `group.write_frame(Frame::new(at, payload))?`, and end it with `group.finish()?` and `let track = track.finish()?`.
- `at` is required where moq-binary stamped the current time: a capture time on a timed track, or `Timestamp::unscaled(key)` on a scale-less one. Each group must start past the one before it.
- `is_used()`: `track.demand().wanted()`.
- The consumers: subscribe to the track and read frames in order (`subscriber.ordered()`, then `next_group` and `group::Consumer::read_frame`, with moq-net's `async` feature). A snapshot reader wants only the newest group; a stream reader that sees a second group has lost records, which `Error::Rolled` used to report.

Readers no longer inflate, so move a track's publisher and readers together.

#### moq-room is retired ([#8450](https://github.com/moq-dev/moq/pull/8450))

The Rust `moq-room` crate (`Room`, `Event`, `chat`, `claims`, and the path helpers) is deleted and gets no 0.22 release; 0.2.25 stays on crates.io. There is no Rust replacement: a room is a path prefix, so follow its participants with `origin::Consumer::announced` under that prefix and subscribe to each participant broadcast with moq-net and hang directly. Accept both spellings 0.2.25 did, a last segment of `camera` or `screen` with or without a `.hang` suffix, and subscribe to the path as announced. `@moq/room` remains the JavaScript room API.

#### MoQ Boy is a demo, no longer published ([#8446](https://github.com/moq-dev/moq/pull/8446))

The `@moq/boy` npm package (with its `@moq/boy/element` entrypoint) and the `moq-boy` crate are no longer published; 0.4.1 and 0.5.28 are their last releases. The code moved to the private `demo/boy` package (the `<moq-boy>` element and viewer UI) and the unpublished `rs/moq-boy` binary that the hosted demo runs. There is no migration path: copy what you need from https://github.com/moq-dev/moq/tree/main/demo/boy and `rs/moq-boy`, or pin the last release. The Nix flake still builds the `moq-boy` package.

## 0.2 -> 0.3

### Origins (#3400, #3804)

`create_broadcast(path, route)` is `origin.publish(path, route)?`, or `create_broadcast(path)` then `broadcast.announce(route)`.
`with_root` plus `scope(prefixes)` is one `scope(root, &patterns)` returning `Result`.
`origin::Info` is `origin::Config`.

### Announcements are prefix routes (#3225, #3770)

`announce::Update` is `{ prefix, route, kind, captures }`.
Skip inactive updates and resolve the broadcast through the origin.
Serve a subtree on demand with `origin.dynamic(prefix, route)`.

```rust
if !update.kind.is_active() {
	continue;
}
let broadcast = consumer.request_broadcast(&update.prefix).await?;
```

### Track renames (#3666)

| Before | After |
| --- | --- |
| `with_latency_max` / `latency_max` | `with_max_age` / `max_age` |
| `write_datagram(Datagram)` | `insert_datagram(sequence, timestamp, payload)` |
| `track::SubscriberControl` | `track::Control` |
| `track::GroupRequest` | `group::Request` |
| `ConnectionStats` | `session::Stats`, with `estimated_send_rate` / `estimated_recv_rate` |

### Oversized groups abort (#3585)

A group past its size limit aborts with `GroupTooLarge` instead of shedding its head.
