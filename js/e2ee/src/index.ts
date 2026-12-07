/**
 * End-to-end encryption for MoQ groups, datagrams, and track names.
 *
 * Implements profile `moq-e2ee-01` from
 * [draft-lcurley-moq-e2ee](https://datatracker.ietf.org/doc/draft-lcurley-moq-e2ee/). Relays
 * forward ciphertext; content keys never enter `@moq/net`, and nothing on the wire says a track is
 * encrypted. Mirrors the Rust `moq-e2ee` crate.
 *
 * A {@link Credential} is what the application distributes out of band. A publisher binds it to a
 * semantic broadcast name and its instance with {@link Credential.produce}, announces its route at
 * {@link Credential.path} under the generation's `instance`, and wraps its `@moq/net` broadcast in
 * a {@link Broadcast.Producer}. A subscriber follows the path, binds the identity of the route it
 * resolved with {@link Credential.consume}, and wraps the broadcast in a
 * {@link Broadcast.Consumer}. Both sides name tracks by their semantic names; only the derived
 * physical names reach `@moq/net`.
 *
 * An application that holds a single track under a name both ends agree on protects it with
 * `generation.produce` and reads it with `generation.consume`, without a broadcast wrapper
 * choosing its name.
 *
 * Every group has a key of its own and every run of `2^16` datagram timestamps shares one, so a
 * broadcast never runs a key out.
 *
 * ```ts
 * const credential = new Credential({ profile: "moq-e2ee-01", context, key: { kid, secret } });
 * const generation = credential.produce("meeting.hang");
 * const route = origin.route(await credential.path("meeting.hang"), {
 *   hidden: true,
 *   identity: { id: generation.instance, epoch: 0n },
 * });
 * const video = await new Broadcast.Producer(route.broadcast, generation).createTrack("video", { timescale });
 * route.announce();
 *
 * const group = await video.appendGroup({ timestamp, payload: keyframe });
 * await group.writeFrame({ timestamp: later, payload: frame });
 * group.finish();
 * video.finish();
 * video.close();
 * ```
 *
 * WebCrypto AES-GCM is asynchronous, so writes return promises and run through a serial pump
 * per track: one AEAD call in flight, net writes in call order. Await each write for backpressure.
 *
 * @module
 */

export * as Broadcast from "./broadcast.ts";
export { Credential } from "./credential.ts";
/** Protected datagram track producers and consumers. */
export * as Datagram from "./datagram.ts";
export type { Name } from "./derive.ts";
export { type Code, Failure } from "./failure.ts";
/** Producing and consuming generations. Types only: a {@link Credential} makes them. */
export type * as Generation from "./generation.ts";
/** Grouped-frame producer and consumer for one protected group. */
export * as Group from "./group.ts";
export { MAX_DATAGRAM_PLAINTEXT, MAX_GROUPED_PLAINTEXT, SECRET_LEN } from "./limits.ts";
export type { Profile } from "./profile.ts";
/** Grouped-frame writers and readers for one protected track. */
export * as Track from "./track.ts";
