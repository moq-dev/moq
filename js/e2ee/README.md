<p align="center">
	<img height="128px" src="https://github.com/moq-dev/moq/blob/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/e2ee

End-to-end encryption for [Media over QUIC](https://moq.dev) groups, datagrams,
and track names, mirroring the Rust `moq-e2ee` crate. Profile `moq-e2ee-01` from
[draft-lcurley-moq-e2ee](https://datatracker.ietf.org/doc/draft-lcurley-moq-e2ee/),
interoperable with Rust's `moq_e2ee`. It wraps `@moq/net` and checks each timestamp with
`@moq/net`'s `Track.rescale(info, timestamp)` before encrypting, so a frame it accepts is one
`@moq/net` accepts.

Relays forward ciphertext. Content keys never enter `@moq/net`, and nothing on the wire says a
track is encrypted.

Experimental, and not yet published to npm.

## Shape

The application distributes the credential's profile, context, and key over its own
authenticated channel. The key pairs a `kid` with its `secret` for rotation.
`credential.produce(broadcast, instance?)` binds the credential to the semantic
broadcast name and the publisher's `@moq/net` identity, minting one when given none, and
returns a `Generation.Producer`, which derives opaque track names and keys. Every group has a
key of its own and every run of `2^16` datagram timestamps shares one, so a broadcast never runs
a key out. `Generation` exports types only: a credential makes every generation.

The application names tracks by their semantic names. `Broadcast.Producer` wraps the
`@moq/net` broadcast and creates each track under its physical name, so only physical names
reach the relays. A physical name is the semantic name encrypted under the generation: a relay
learns only its length rounded up to 16 bytes. `createTrack` resolves once the net track has
committed its timescale, so every write is checked against it. `close()` ends the wrapped
broadcast.

```ts
import { Broadcast, Credential } from "@moq/e2ee";
import { Time } from "@moq/net";

const credential = new Credential({ profile: "moq-e2ee-01", context, key: { kid, secret } });
const generation = credential.produce("meeting.hang");
// The route announces the generation's instance, so subscribers bind the same one.
const route = origin.route(await credential.path("meeting.hang"), {
	hidden: true,
	identity: { id: generation.instance, epoch: 0n },
});
const video = await new Broadcast.Producer(route.broadcast, generation).createTrack("video", {
	timescale: Time.Timescale.MILLI,
});
// Undefined while a live track already holds the name.
if (!video) throw new Error("track name taken");
route.announce();

const group = await video.appendGroup({ timestamp: Time.Timestamp.now(), payload: frame });
group.finish();
video.finish();
video.close();
```

A subscriber follows `credential.path(broadcast)` with `origin.follow(path)`, binds the identity
of the route it resolved with `credential.consume(broadcast, identity)`, and wraps the broadcast
in a `Broadcast.Consumer`. On a wire that carries no identity (older than lite-07, or MoQ
Transport) the session mints one, which names no publisher and is refused: the application hands
the instance over on its own channel. `(await consumer.track(semantic)).subscribe()` opens the
track a decrypted catalog names, and `close()` releases the wrapped broadcast.

An application that holds a single track under a name both ends agree on protects it with
`generation.produce(track, semantic)` and reads it with `generation.consume(subscriber,
semantic)`, whatever the track's wire name.

A stable instance promises that its group starts and datagram timestamps never go back, across
restarts too, since each names a key and nonce. A cloned process image (a `fork` without `exec`,
or a restored VM snapshot or checkpoint) that keeps the instance breaks that promise: it must
produce under a fresh one.

## Processing

WebCrypto AES-GCM is asynchronous, so writes return promises. Each track producer and
subscriber runs one serial pump: one AEAD call in flight. Producer net writes land in call
order, so a frame's index always matches its transport position. Await each write for
backpressure. Subscriber reads wait for the network outside the pump, so a stalled group
never holds up another group's opens.

Finish each group with `group.finish()` and declare the track's end with `track.finish()`.
Groups already created remain writable until they finish or the track is released.
`track.close()` releases the producer, draining a declared end; without `finish()` it
cancels the unfinished track. Use `abort(error)` on a track, or `abort()` on a group, to end it,
and await its `closed` outcome to observe completion. A group finish drains its queued writes
unless the track aborts. A track's declared end remains abortable until its outcome settles or
the producer is released.

A grouped frame that fails to open ends the track with that `Failure`; a datagram that fails to
open, or repeats a timestamp already opened, is dropped and counted in `rejected` while the track
continues. A consumer keeps the 1024 greatest timestamps it opened as its duplicate window.
