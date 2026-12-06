[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-e2ee

End-to-end encryption for [Media over QUIC](https://moq.dev) groups, datagrams,
and track names. Profile `moq-e2ee-01` from
[draft-lcurley-moq-e2ee](https://datatracker.ietf.org/doc/draft-lcurley-moq-e2ee/).

Relays forward ciphertext. Content keys never enter `moq-net`, and nothing on the wire says a
track is encrypted.

Experimental: see [MIGRATE.md](MIGRATE.md) for each breaking change.

## Shape

The application distributes the credential's profile, context, and key over its own
authenticated channel. The key pairs a `kid` with its `secret` for rotation.
`credential.produce(broadcast, instance)` binds the credential to the
semantic broadcast name and the publisher's `moq_net::Identity`, minting one when given none,
and returns a `generation::Producer`, which derives opaque track names and keys. Every group has
a key of its own and every run of `2^16` datagram timestamps shares one, so a broadcast never
runs a key out.

The application names tracks by their semantic names. `broadcast::Producer` wraps the
`moq-net` broadcast and creates each track under its physical name, so only physical names
reach the relays. A physical name is the semantic name encrypted under the generation: a relay
learns only its length rounded up to 16 bytes. A track served on demand is reserved with
`reserve_track` and accepted once its demand shows a subscriber.

```rust
let key = credential::Key { kid, secret };
let credential = Credential::new(credential::Config::new(Profile::E2ee01, context, key))?;
let generation = credential.produce("meeting.hang", None)?;
// The route announces the generation's instance, so subscribers bind the same one.
let options = RouteOptions::hidden().with_identity(generation.instance().clone(), 0);
let route = origin.route(&credential.path("meeting.hang")?, options)?;
let protected = broadcast::Producer::new(route.broadcast().clone(), generation.clone());
let video = protected.create_track("video", None)?.context("video already exists")?;
route.announce()?;
```

A subscriber follows `credential.path(broadcast)` with `origin.follow(path, None)`, binds the
identity of the route it resolved with `credential.consume(broadcast, identity)`, and wraps the
broadcast in a `broadcast::Consumer`. On a wire that carries no identity (older than lite-07, or
MoQ Transport) the session mints one, which names no publisher and is refused: the application
hands the instance over on its own channel. `track(semantic)?.subscribe(subscription)` opens
the track a decrypted catalog names.

An application that holds a single track under a name both ends agree on protects it with
`generation.produce(track, semantic)` and reads it with `generation.consume(subscriber,
semantic)`, whatever the track's wire name.

A stable instance promises that its group starts and datagram timestamps never go back, across
restarts too, since each names a key and nonce. A cloned process image (a `fork` without `exec`,
or a restored VM snapshot or checkpoint) that keeps the instance breaks that promise: it must
produce under a fresh one.

## Processing

AES-128-GCM is inline and synchronous. `cargo bench -p moq-e2ee --bench protect` measures the whole
protected write path, including the `moq-net` group: a 1 KiB grouped frame, its key derivation
included, and a 160-byte Opus-sized datagram each cost a few microseconds or less on one core,
so encryption is a tiny fraction of real time and there is no async pump.

Memory is bounded: a producer retains no ciphertext, and a consumer keeps the 1024 greatest
timestamps it opened as its duplicate window.
