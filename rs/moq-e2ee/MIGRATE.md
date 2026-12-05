# Migrating moq-e2ee

How to update your code for each breaking change, newest first.

## 0.0.26 -> 0.0.27

### Profile `moq-e2ee-01` ([#10184](https://github.com/moq-dev/moq/pull/10184))

The payload, physical name, and path derivations follow the finished profile `moq-e2ee-01` of [draft-lcurley-moq-e2ee](https://datatracker.ietf.org/doc/draft-lcurley-moq-e2ee/).
They do not interoperate with `moq-e2ee-00`: upgrade every publisher and subscriber of a broadcast together.

The credential names its profile, `Config` is built with `new`, and the key ID and secret travel together as a `credential::Key`:

```rust
// Before
let credential = Credential::new(credential::Config { context, kid, secret })?;

// After
let credential = Credential::new(credential::Config::new(Profile::E2ee01, context, credential::Key { kid, secret }))?;
```

`Epoch` and `Generation` are gone, and the instance is no longer a path suffix.
A publisher binds the semantic broadcast name and its `moq_net::Identity` (minted when you pass `None`, or your own stable one, whose group starts and datagram timestamps never go back), publishes at the bare opaque path, and announces the identity on its route.
It wraps the broadcast in a `broadcast::Producer` and names tracks by their semantic names:

```rust
// Before
let generation = credential.generation(Epoch::mint());
let path = credential.path("meeting.hang")?.join(generation.epoch().as_str());
let name = generation.name("video")?;
let mut video = generation.produce(broadcast.create_track(name.as_str(), info)?)?;
let mut group = video.append_group()?;
group.write_frame(timestamp, &payload)?;

// After
let generation = credential.produce("meeting.hang", None)?;
let options = RouteOptions::hidden().with_identity(generation.instance().clone(), 0);
let route = origin.route(&credential.path("meeting.hang")?, options)?;
let protected = broadcast::Producer::new(route.broadcast().clone(), generation);
let video = protected.create_track("video", info)?.context("video already exists")?;
// Announce once the tracks a subscriber needs first exist.
route.announce()?;
let mut group = video.append_group(group::Frame::new(timestamp, payload))?;
```

The first frame opens the group, which starts at that frame's timestamp, and each later frame is `group.write_frame(group::Frame::new(timestamp, payload))`.
`create_group` is gone: a group start at or below one already written is refused with `Error::Reuse`.
A track served on demand is reserved with `protected.reserve_track("video")` and accepted once its `demand()` shows a subscriber.

A subscriber follows the bare path and binds the identity of the route it resolved, in place of parsing the path's epoch:

```rust
// Before
let generation = credential.generation(suffix.parse::<Epoch>()?);
let name = generation.name("video")?;
let mut reader = generation.consume(remote.track(name.as_str())?.subscribe(subscription).await?)?;

// After
let identity = remote.info().identity.clone().filter(|identity| !identity.is_minted());
let consuming = credential.consume("meeting.hang", identity.unwrap_or(delivered))?;
let protected = broadcast::Consumer::new(remote, consuming);
let mut reader = protected.track("video")?.subscribe(subscription).await?;
```

A wire older than lite-07, or MoQ Transport, carries no identity, so the session mints one; it names no publisher and `consume` refuses it with `Error::Identity`. Deliver the instance (`delivered` above) over your own authenticated channel.

Datagrams are their own track kind with their own timestamps:

- `track::Producer::{append_datagram, insert_datagram}` are replaced by `protected.create_datagrams("audio", info)?`, whose `datagram::Producer::write(datagram::Datagram::new(timestamp, payload))` keys the datagram by its timestamp, which must rise.
- `track::Consumer::{poll_recv_datagram, recv_datagram}` are replaced by `protected.datagrams("audio")?`, whose `datagram::Consumer::poll_recv` yields each authentic `Datagram { timestamp, payload }`.
- `datagram::Event` is gone: rejected datagrams are dropped and counted in `rejected()`.

Each group, and each run of `2^16` datagram timestamps, has its own key, so `Error::Exhausted` is gone; drop its handling.

Renames:

- `track::Consumer` is now `track::Subscriber`; `track::Consumer` is the lazy handle `broadcast::Consumer::track` returns.
- `group::Frame.plaintext` is `payload`, and a group's `sequence()` is `start()`.
- `name()` is the semantic name on every handle; `physical()` is the name on the wire.
<!-- pending #10616 -->
- `track::Producer::abort` is gone: drop the producer to end its track unfinished, which readers see as a drop. To refuse with an error, reject a reserved or requested track before accepting it (`track::Request::reject`).
<!-- /pending -->
- `credential::Config`, `group::Frame`, and `datagram::Datagram` are `#[non_exhaustive]`: build them with `new`.

`generation::Producer::{produce, produce_datagrams}` and `generation::Consumer::{consume, consume_datagrams}` protect a single track you already hold under a semantic name both ends agree on, whatever its wire name.

Async wrappers are opt-in: enable the `async` Cargo feature to keep awaiting `read_frame`, `recv_group`, `recv`, and the request and close futures (`moq-e2ee = { version = "...", features = ["async"] }`, also with `default-features = false`).
The matching `poll_*` methods are always available.
