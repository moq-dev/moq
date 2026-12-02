# Migrating moq-e2ee

How to update your code for each breaking change, newest first.

## 0.0.26 -> 0.0.27

### Profile `moq-e2ee-01` ([#10184](https://github.com/moq-dev/moq/pull/10184))

The payload, physical name, and path derivations follow the finished profile `moq-e2ee-01` of [draft-lcurley-moq-e2ee](https://datatracker.ietf.org/doc/draft-lcurley-moq-e2ee/).
They do not interoperate with `moq-e2ee-00`: upgrade every publisher and subscriber of a broadcast together.

The credential names its profile:

```rust
// Before
let credential = Credential::new(credential::Config { context, kid, secret })?;

// After
let credential = Credential::new(credential::Config::new(Profile::E2ee01, context, kid, secret))?;
```

`Epoch` is gone. A generation binds the semantic broadcast name and the publisher's `moq_net::Identity`, minted when you pass none or your own stable one, whose group starts and datagram timestamps never go back:

```rust
// Before
let generation = credential.produce();
let options = RouteOptions::hidden().with_identity(generation.epoch().identity(), 0);
let epoch = Epoch::of(&remote).unwrap_or_else(|| generation.epoch().clone());
let consuming = credential.consume(epoch);

// After
let generation = credential.produce("meeting.hang", None)?;
let options = RouteOptions::hidden().with_identity(generation.instance().clone(), 0);
let instance = remote.info().identity.clone().filter(|identity| !identity.is_minted());
let consuming = credential.consume("meeting.hang", instance.unwrap_or(app_supplied))?;
```

A session-minted identity names no publisher, so `consume` refuses it with `Error::Identity`; on a wire that carries none, hand the instance over on your own channel.

Each group, and each run of `2^16` datagram timestamps, has its own key, so `Error::Exhausted` is gone; drop its handling.

The wrappers take moq-net's names and shapes:

- `broadcast::Consumer::subscribe(name, subscription)` is `track(name)?.subscribe(subscription)`, which resolves to a `track::Subscriber` (formerly `track::Consumer`).
- `name()` is the semantic name on every handle; `physical()` is the name on the wire.
- `track::Producer::append_group` takes a `group::Frame { timestamp, payload }` (formerly `plaintext`), `group::Producer::write_frame` takes one too, `track::Producer::create_group` is gone, and `track::Producer::abort` takes an error. `group::Producer::abort` takes none, as moq-net's does.
- `datagram::Producer::write` takes a `datagram::Datagram`, and `abort` takes an error.
- `datagram::Event` is gone: `datagram::Consumer::poll_recv` yields each authentic `Datagram`, and `rejected()` counts the dropped ones.
- `credential::Config`, `group::Frame`, and `datagram::Datagram` are `#[non_exhaustive]`: build them with `new`.

`generation::Producer::{produce, produce_datagrams}` and `generation::Consumer::{consume, consume_datagrams}` are public again: protect a track you already hold under a semantic name both ends agree on, whatever its wire name.

### Async wrappers are opt-in

Enable the `async` Cargo feature to keep awaiting `read_frame`, `recv_group`, `recv`,
`requested_track`, `requested`, and `closed`:
`moq-e2ee = { version = "...", features = ["async"] }`. This also applies with
`default-features = false`. The feature is off by default; the matching `poll_*` methods stay
available without it. Signatures, ciphertext, and track names are unchanged.

### Datagrams are their own track kind ([#7752](https://github.com/moq-dev/moq/pull/7752))

`moq_e2ee::track::Producer::{append_datagram, insert_datagram}` and `moq_e2ee::track::Consumer::{poll_recv_datagram, recv_datagram}` are removed. Create a datagram track with `moq_e2ee::broadcast::Producer::create_datagrams(name, info)` and read it with `moq_e2ee::broadcast::Consumer::datagrams(name)`, which return `datagram::Producer` (`append`, `insert`) and `datagram::Consumer` (`recv`, yielding the same `datagram::Event`). Its sequence is its own, not the stream track's group counter, and its key domain stays separate.

### Tracks are named semantically through `broadcast` wrappers (#5876)

`generation::Producer::produce` and `generation::Consumer::consume` are private.
Wrap the broadcast in a `broadcast::Producer` or `broadcast::Consumer` and name tracks by their semantic names; the wrapper derives the physical name.

```rust
// Before
let name = generation.name("video")?;
let video = generation.produce(broadcast.create_track(name.as_str(), info)?)?;
let subscriber = remote.track(name.as_str())?.subscribe(subscription).await?;
let reader = consuming.consume(subscriber)?;

// After
let video = moq_e2ee::broadcast::Producer::new(broadcast, generation).create_track("video", info)?;
let reader = moq_e2ee::broadcast::Consumer::new(remote, consuming)
	.subscribe("video", subscription)?
	.await?;
```

A track served on demand is reserved up front with `broadcast::Producer::reserve_track` and accepted once its `demand()` shows a subscriber.

### The epoch comes from the route (#4942)

The protected path is the opaque broadcast path; the publisher epoch is read from the route's instance instead of a path suffix.
On wires that do not carry an instance, the session mints one, so the application supplies the epoch.
Drop `join_epoch` and `split_epoch`: create the broadcast's route under the generation's `moq_e2ee::Epoch` as its instance, with `RouteOptions::hidden().with_instance(generation.epoch().instance(), 0)`, and read it back from the resolved broadcast with `moq_e2ee::Epoch::of(&broadcast)`.
