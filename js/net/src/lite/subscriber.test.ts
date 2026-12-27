import { expect, spyOn, test } from "bun:test";
import { Duration, Elapsed, Instant, timeout, yieldNow } from "@moq/clock";
import { type Getter, Signal } from "@moq/signals";
import type { RouteOptions } from "../announced.ts";
import type { Grant } from "../auth.ts";
import type { AuthSession } from "../auth_session.ts";
import { GrantView, Tally } from "../auth_tally.ts";
import { Viewers } from "../bandwidth.ts";
import { useManualClock } from "../clock.test-util.ts";
import type { Probe as ProbeStats } from "../connection/stats.ts";
import {
	error,
	fromTransport,
	ProtocolViolation,
	reason,
	SessionCode,
	SessionError,
	Skipped,
	StreamCode,
	StreamError,
	TimestampMismatch,
	toTransport,
} from "../error.ts";
import { Encoder } from "../flate/encoder.ts";
import type { Consumer as GroupConsumer } from "../group.ts";
import { type Hop, isAnonymous, MAX_HOPS, toHop, UNKNOWN_HOP, WireRoute } from "../hop.ts";
import * as Identity from "../identity.ts";
import { hooks, type Run } from "../internal.ts";
import { GRACE, MAX_RUNS } from "../ledger.ts";
import * as Path from "../path.ts";
import { Front } from "../resume.ts";
import { concat, Reader, Writer } from "../stream.ts";
import { everyRange, LATEST, withMax } from "../subscription.test-util.ts";
import { Timestamp } from "../time.ts";
import type { Producer } from "../track.ts";
import { fakeTransport } from "../transport.test-util.ts";
import { RESERVED, UNBOUNDED } from "../util/key.ts";
import { LIMITS, type Limits, SEGMENT_BYTES } from "../util/limits.ts";
import { Budget } from "../util/yield.ts";
import {
	type Add,
	type AnnounceBroadcast,
	AnnounceInit,
	AnnounceOk,
	type Claim,
	decodeAnnounceBroadcast,
	decodeAnnounceBroadcastMaybe,
	encodeAnnounceBroadcast,
	ownClaim,
} from "./announce.ts";
import { closeViolation } from "./error.ts";
import { Group } from "./group.ts";
import { Probe } from "./probe.ts";
import { ProbeLevel, Setup } from "./setup.ts";
import { DataType, StreamId } from "./stream.ts";
import {
	type Edge,
	encodeSubscribeResponse,
	LiveRanges,
	Subscribe,
	SubscribeDrop,
	SubscribeEnd,
	SubscribeOk,
	SubscribeOld,
	type SubscribeResponse,
	SubscribeSkip,
	SubscribeStart,
	SubscribeUpdate,
	type WireRange,
} from "./subscribe.ts";
import { Minted, oldest, Subscriber } from "./subscriber.ts";
import { Track, TrackInfo } from "./track.ts";
import { hasLengthFirst, hasRanges, hasTrackStream, Version, versionName } from "./version.ts";

const manual = useManualClock();

/**
 * The SUBSCRIBE_START answering range `id` at `start`: on lite-07 with `largest`, by default that
 * the track has no group yet, which a range following the live edge may be answered with.
 */
function answer(version: Version, start: bigint | undefined, id = 0n, largest: Edge = "empty"): SubscribeStart {
	return new SubscribeStart({ id, start, largest: hasRanges(version) ? largest : "unknown" });
}

/** A lite-07 live range asking every group within `max` milliseconds, or every group for `null`. */
const live = (max: number | null): WireRange => ({ start: { live: { latest: max === 0, max } } });

// The oldest group the upstream says it holds places every live join, so the copy hears it from any
// answered live range reaching back, whatever its max age, and from none asking the latest group
// alone, a bounded history, or nothing answered yet. Mirrors the Rust
// `the_oldest_group_is_what_a_live_range_reaching_back_starts_at`.
test("the oldest group is what a live range reaching back starts at", () => {
	const at = (ranges: WireRange[], starts: [bigint, bigint | undefined][]) =>
		oldest({ live: new LiveRanges(Version.DRAFT_07, ranges), starts: new Map(starts) });
	expect(at([live(0)], [[0n, 9n]])).toBeUndefined();
	expect(at([{ start: { time: 3n } }], [[0n, 3n]])).toBeUndefined();
	expect(at([live(0), live(5000)], [[0n, 9n]])).toBeUndefined();
	expect(
		at(
			[live(0), live(5000)],
			[
				[0n, 9n],
				[1n, 4n],
			],
		),
	).toEqual({ group: 4n, through: undefined });
	expect(at([live(null)], [[0n, 2n]])).toEqual({ group: 2n, through: undefined });
	expect(at([{}], [[0n, 0n]])).toEqual({ group: 0n, through: undefined });
	// An open one says nothing until a group lands.
	expect(at([live(5000)], [[0n, undefined]])).toBeUndefined();

	// A bounded range says so of the readers it covers, beside an open one still unanswered.
	const bounded: WireRange = { ...live(5000), end: { time: 7n } };
	expect(at([bounded, live(5000)], [[0n, 4n]])).toEqual({ group: 4n, through: 7n });
	// Holding nothing through its end, the oldest group is past it.
	expect(at([bounded, live(5000)], [[0n, undefined]])).toEqual({ group: 8n, through: 7n });
	// The open one answers every reader.
	expect(
		at(
			[bounded, live(5000)],
			[
				[0n, undefined],
				[1n, 5n],
			],
		),
	).toEqual({ group: 5n, through: undefined });
});

test("closing the subscriber suppresses probe stream warnings", async () => {
	let readable!: ReadableStreamDefaultController<Uint8Array>;
	const quic = fakeTransport({
		createBidirectionalStream: async () => ({
			readable: new ReadableStream<Uint8Array>({ start: (controller) => (readable = controller) }),
			writable: new WritableStream<Uint8Array>(),
		}),
	});
	const subscriber = new Subscriber(quic, Version.DRAFT_03, toHop(1n), new Signal<ProbeStats>({}));
	const warn = spyOn(console, "warn").mockImplementation(() => {});

	try {
		const probe = subscriber.runProbe();

		await Promise.resolve();
		await Promise.resolve();
		subscriber.close();
		readable.error(new Error("session closed"));
		await probe;

		expect(warn).not.toHaveBeenCalled();
	} finally {
		warn.mockRestore();
	}
});

// Drives a Subscriber's announce stream directly: the harness plays the peer, writing
// forged announce messages into the stream the subscriber opens. On lite-07 they are the
// peer's Announce Stream instead, delivered in order as the session does.
function announceHarness(version: Version, origin = 1n, grant?: Getter<Grant | undefined>, limits: Limits = LIMITS) {
	const routed = version === Version.DRAFT_07;
	const reading = Promise.withResolvers<void>();
	let inbound!: ReadableStreamDefaultController<Uint8Array>;
	// Resolves with the reason once the subscriber resets the stream, which is how a peer
	// learns it violated the protocol. Never resolving is the failure this observes.
	let onAbort!: (reason: unknown) => void;
	const aborted = new Promise<unknown>((resolve) => (onAbort = resolve));
	// Resolves once the subscriber ends the session, which is what the draft requires of a
	// protocol violation: a stream reset alone would let the peer repeat it on the next one.
	let onSessionClose!: (info?: WebTransportCloseInfo) => void;
	const sessionClosed = new Promise<WebTransportCloseInfo | undefined>((resolve) => (onSessionClose = resolve));
	const quic = fakeTransport({
		createBidirectionalStream: async () => ({
			// A pull with no read-ahead means the request writes have finished.
			readable: new ReadableStream<Uint8Array>(
				{
					start: (controller) => (inbound = controller),
					pull: () => reading.resolve(),
				},
				{ highWaterMark: 0 },
			),
			writable: new WritableStream<Uint8Array>({ abort: (reason) => void onAbort(reason) }),
		}),
		// Lite-07: the subscriber's own Announce Stream, whose first write is its request.
		createUnidirectionalStream: async () => new WritableStream<Uint8Array>({ write: () => reading.resolve() }),
		close: (info?: WebTransportCloseInfo) => {
			// WebTransport throws rather than closing when the reason exceeds 1024 bytes of
			// UTF-8. Enforced here so an unbounded reason fails as a session that stayed up,
			// which is what it does in a browser, rather than as a long string.
			if (new TextEncoder().encode(info?.reason ?? "").byteLength > 1024) {
				throw new TypeError("close reason exceeds 1024 bytes");
			}
			onSessionClose(info);
		},
	});

	const subscriber = new Subscriber(quic, version, toHop(origin), undefined, undefined, undefined, grant, limits);

	const send = async (f: (w: Writer) => Promise<void>) => {
		const written: Uint8Array[] = [];
		const writer = new Writer(
			new WritableStream<Uint8Array>({ write: (chunk) => void written.push(new Uint8Array(chunk)) }),
			version,
		);
		await f(writer);
		writer.close();
		await writer.closed;

		const total = written.reduce((sum, c) => sum + c.byteLength, 0);
		const out = new Uint8Array(total);
		let offset = 0;
		for (const chunk of written) {
			out.set(chunk, offset);
			offset += chunk.byteLength;
		}
		if (!routed) {
			inbound.enqueue(out);
			return;
		}
		// A violation ends the session, as the connection does for one on the peer's Announce Stream.
		try {
			const reader = new Reader(undefined, out, version);
			while (!(await reader.done())) await subscriber.announce(await decodeAnnounceBroadcast(reader, version));
		} catch (err) {
			const violation = closeViolation(quic, err);
			if (!violation) throw err;
			subscriber.close(violation);
		}
	};
	// The peer answers the request: ANNOUNCE_OK, on whichever stream the version carries it.
	const ok = () =>
		send((w) =>
			routed ? encodeAnnounceBroadcast(w, { status: "ok" }, version) : new AnnounceOk(PEER, 0).encode(w, version),
		);

	// The reason the subscriber reset the stream, or a prompt rejection if it never did.
	// A peer that is not told about its own violation should fail the test visibly rather
	// than hang it out to the suite timeout.
	const abortReason = async () => {
		try {
			return reason(error(await timeout(Duration.millis(250), aborted)));
		} catch (error) {
			if (error instanceof Elapsed) throw new Error("stream was never aborted");
			throw error;
		}
	};

	// Rejects promptly if the session outlives the violation, rather than hanging the test.
	const sessionEnded = async () => {
		try {
			return await timeout(Duration.millis(250), sessionClosed);
		} catch (error) {
			if (error instanceof Elapsed) throw new Error("session was never closed");
			throw error;
		}
	};

	return {
		subscriber,
		send,
		ok,
		// The peer FINs the announce stream.
		finish: () => (routed ? subscriber.announceFinished() : inbound.close()),
		abortReason,
		sessionEnded,
		settle: async () => {
			await reading.promise;
			await yieldNow();
		},
	};
}

const PUBLISHER_A = toHop(7n);
const PUBLISHER_B = toHop(8n);
const PUBLISHER_C = toHop(9n);
const PEER = toHop(2n);

/**
 * Write a claim the way `version` carries it: before lite-07 with its hop chain, and on lite-07
 * naming its identity, at no cost.
 */
function claimer(version: Version) {
	return async (w: Writer, suffix: Path.Valid, { identity, hops }: { identity?: Identity.Valid; hops: Hop[] }) => {
		if (version !== Version.DRAFT_07) {
			await encodeAnnounceBroadcast(w, { status: "active", suffix, hops }, version);
			return;
		}
		if (!identity) throw new Error("a lite-07 claim names its identity");
		await encodeAnnounceBroadcast(w, { status: "start", suffix, identity, claim: ownClaim(0n) }, version);
	};
}

test("an announce consumer closed while its stream opens sends nothing on it", async () => {
	const opening = Promise.withResolvers<void>();
	let written = 0;
	let closed = false;
	const quic = fakeTransport({
		createBidirectionalStream: async () => {
			await opening.promise;
			return {
				readable: new ReadableStream<Uint8Array>(),
				writable: new WritableStream<Uint8Array>({
					write: () => void written++,
					close: () => {
						closed = true;
					},
				}),
			};
		},
	});
	const subscriber = new Subscriber(quic, Version.DRAFT_06, toHop(1n));

	const announced = subscriber.wireRoutes(Path.from("room"));
	announced.close();
	// The slot frees up only after the consumer left.
	opening.resolve();
	await yieldNow();
	expect(written).toBe(0);
	expect(closed).toBe(true);
});

test("a local empty hop chain is not anonymous", () => {
	expect(isAnonymous(WireRoute.default)).toBe(false);
	expect(isAnonymous({ hops: [UNKNOWN_HOP], cost: WireRoute.default.cost })).toBe(true);
});

test("a max-length chain plus withheld responder is dropped", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();

	const hops = Array.from({ length: MAX_HOPS }, (_, i) => toHop(BigInt(i + 1)));
	await send((w) => new AnnounceOk(UNKNOWN_HOP, 0).encode(w, Version.DRAFT_06));
	await send((w) =>
		encodeAnnounceBroadcast(w, { status: "active", suffix: Path.from("full"), hops }, Version.DRAFT_06),
	);
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [PUBLISHER_A] },
			Version.DRAFT_06,
		),
	);
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("room"),
		kind: "start",
		route: { hops: [PUBLISHER_A, UNKNOWN_HOP] },
	});

	announced.close();
	subscriber.close();
});

test("an unidentified responder keeps hop 0 on a nonempty chain", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(UNKNOWN_HOP, 0).encode(w, Version.DRAFT_06));
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [PUBLISHER_A] },
			Version.DRAFT_06,
		),
	);
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("room"),
		kind: "start",
		route: { hops: [PUBLISHER_A, UNKNOWN_HOP] },
	});

	announced.close();
	subscriber.close();
});

test("a received hop list naming no publisher stays anonymous", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(UNKNOWN_HOP, 0).encode(w, Version.DRAFT_06));
	await send((w) =>
		encodeAnnounceBroadcast(w, { status: "active", suffix: Path.from("room"), hops: [] }, Version.DRAFT_06),
	);
	const update = await announced.next();
	expect(update).toMatchObject({ prefix: Path.from("room"), kind: "start", route: { hops: [UNKNOWN_HOP] } });
	expect(update && isAnonymous(update.route)).toBe(true);

	announced.close();
	subscriber.close();
});

test("a received chain starting with hop 0 is forwarded unchanged", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_06));
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [UNKNOWN_HOP, PUBLISHER_A] },
			Version.DRAFT_06,
		),
	);
	const update = await announced.next();
	expect(update).toMatchObject({ prefix: Path.from("room"), kind: "start" });
	expect(update?.route.hops).toEqual([UNKNOWN_HOP, PUBLISHER_A, PEER]);

	announced.close();
	subscriber.close();
});

test("an update moves the route in place, even from another publisher", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();
	const room = Path.from("room");

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_06));
	await send((w) =>
		encodeAnnounceBroadcast(w, { status: "active", suffix: room, hops: [PUBLISHER_A] }, Version.DRAFT_06),
	);
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "start" });
	const held = subscriber.consume(room);

	// Same publisher over an identical route: no metadata to forward, so nothing surfaces.
	await send((w) => encodeAnnounceBroadcast(w, { status: "update", id: 0n, hops: [PUBLISHER_A] }, Version.DRAFT_06));

	// A reprice from the same publisher surfaces, which proves the identical update above
	// emitted nothing. The same publisher keeps sharing one broadcast.
	await send((w) =>
		encodeAnnounceBroadcast(w, { status: "update", id: 0n, hops: [PUBLISHER_A], cost: 4n }, Version.DRAFT_06),
	);
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "update" });
	const same = subscriber.consume(room);
	expect(same.closed).toBe(held.closed);

	// A different publisher took the path: an in-place update, never a retraction.
	await send((w) => encodeAnnounceBroadcast(w, { status: "update", id: 0n, hops: [PUBLISHER_B] }, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({
		prefix: room,
		kind: "update",
		route: { hops: [PUBLISHER_B, PEER] },
	});

	// The path still names the same broadcast, so the next consume shares it.
	expect(subscriber.consume(room).closed).toBe(held.closed);
	expect(held.closed.peek()).toBeUndefined();

	// A third publisher is another update, still the same broadcast.
	await send((w) => encodeAnnounceBroadcast(w, { status: "update", id: 0n, hops: [PUBLISHER_C] }, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({
		prefix: room,
		kind: "update",
		route: { hops: [PUBLISHER_C, PEER] },
	});
	expect(subscriber.consume(room).closed).toBe(held.closed);

	await send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: 0n }, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "end" });

	announced.close();
	subscriber.close();
});

for (const [name, v] of [
	["lite-06", Version.DRAFT_06],
	["lite-07", Version.DRAFT_07],
] as const) {
	test(`a starred claim is kept on record but never listed on ${name}`, async () => {
		const { subscriber, send, ok, settle } = announceHarness(v);
		const announced = subscriber.wireRoutes();
		await settle();
		await ok();

		// No origin accepts a `*`, so a listing never reports one; its id still retires cleanly.
		const room = Path.from("room/ok");
		await send((w) => claimer(v)(w, Path.from("room/*"), { identity: Identity.random(), hops: [PUBLISHER_A] }));
		await send((w) => claimer(v)(w, room, { identity: Identity.random(), hops: [PUBLISHER_A] }));
		expect(await announced.next()).toMatchObject({ prefix: room, kind: "start" });
		await send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: 0n }, v));
		await send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: 1n }, v));
		expect(await announced.next()).toMatchObject({ prefix: room, kind: "end" });

		announced.close();
		subscriber.close();
	});
}

test("a lite-07 restart replaces the identity, and the next consume subscribes fresh", async () => {
	const { subscriber, send, ok, settle } = announceHarness(Version.DRAFT_07);
	const announced = subscriber.wireRoutes();
	await settle();
	const room = Path.from("room");

	const v = Version.DRAFT_07;
	await ok();
	const first = Identity.random();
	await send((w) => claimer(v)(w, room, { identity: first, hops: [] }));
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "start", route: { identity: first } });
	const held = subscriber.consume(room);

	// Another identity is another claim, started before the one it replaces ends: a restart, and
	// the handle already out stays.
	let last = 0n;
	for (const identity of [Identity.random(), Identity.random()]) {
		const ended = last++;
		await send(async (w) => {
			const claim = { ...ownClaim(0n), cost: 3n };
			await encodeAnnounceBroadcast(w, { status: "start", suffix: room, identity, claim }, v);
			await encodeAnnounceBroadcast(w, { status: "endedId", id: ended }, v);
		});
		const restarted = await announced.next();
		// Priced past the claim's cost and this session's link.
		expect(restarted).toMatchObject({ prefix: room, kind: "restart", route: { cost: 4n } });
		expect(restarted?.route.identity).toBe(identity);
		const fresh = subscriber.consume(room);
		expect(fresh.closed).not.toBe(held.closed);
		expect(held.closed.peek()).toBeUndefined();
		fresh.close();
	}

	await send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: last }, v));
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "end" });

	held.close();
	announced.close();
	subscriber.close();
});

test("lite-07 sends a burst of sibling watches in one request", async () => {
	const { subscriber, ok, settle } = announceHarness(Version.DRAFT_07);
	const a = subscriber.wireRoutes(Path.from("a"));
	const b = subscriber.wireRoutes(Path.from("b"));
	await settle();
	await ok();
	await subscriber.announce({ status: "synced", prefix: 0n });
	expect(a.synced.peek()).toBe(true);
	expect(b.synced.peek()).toBe(false);
	await subscriber.announce({ status: "synced", prefix: 1n });
	expect(b.synced.peek()).toBe(true);
	a.close();
	b.close();
	subscriber.close();
});

test("lite-07 releases an empty snapshot during a disjoint edit", async () => {
	const { subscriber, ok, settle } = announceHarness(Version.DRAFT_07);
	const a = subscriber.wireRoutes(Path.from("a"));
	await ok();
	const b = subscriber.wireRoutes(Path.from("b"));
	await settle();
	const c = subscriber.wireRoutes(Path.from("c"));
	await subscriber.announce({ status: "synced", prefix: 0n });
	expect(a.synced.peek()).toBe(true);
	const child = subscriber.wireRoutes(Path.from("a/child"));
	await settle();
	expect(child.synced.peek()).toBe(true);
	for (const reader of [b, c]) expect(reader.synced.peek()).toBe(false);
	await ok();
	await subscriber.announce({ status: "synced", prefix: 1n });
	expect(b.synced.peek()).toBe(true);
	expect(c.synced.peek()).toBe(false);
	for (const reader of [a, b, c, child]) reader.close();
	subscriber.close();
});

test("lite-07 reconsiders deferred sync when a hidden watch leaves mid-edit", async () => {
	const { subscriber, ok, settle } = announceHarness(Version.DRAFT_07);
	const a = subscriber.wireRoutes(Path.from("a"));
	await ok();
	const b = subscriber.wireRoutes(Path.from("b"));
	await settle();
	const hidden = subscriber.wireRoutes(Path.from("a/.private"));
	await subscriber.announce({ status: "synced", prefix: 0n });
	expect(hidden.synced.peek()).toBe(false);
	expect(a.synced.peek()).toBe(false);
	hidden.close();
	await settle();
	expect(a.synced.peek()).toBe(true);
	expect(b.synced.peek()).toBe(false);
	a.close();
	b.close();
	subscriber.close();
});

test("lite-07 a retiring parent cannot sync a replacement child", async () => {
	const { subscriber, ok, settle } = announceHarness(Version.DRAFT_07);
	const parent = subscriber.wireRoutes(Path.from("a"));
	const child = subscriber.wireRoutes(Path.from("a/x"));
	await ok();
	parent.close();
	await settle();
	const again = subscriber.wireRoutes(Path.from("a"));
	await subscriber.announce({ status: "synced", prefix: 0n });
	for (const reader of [child, again]) expect(reader.synced.peek()).toBe(false);
	await ok();
	await subscriber.announce({ status: "synced", prefix: 1n });
	expect(child.synced.peek()).toBe(false);
	await ok();
	await subscriber.announce({ status: "synced", prefix: 2n });
	for (const reader of [child, again]) {
		expect(reader.synced.peek()).toBe(true);
		reader.close();
	}
	subscriber.close();
});

test("lite-07 waits for the replacement prefix and releases siblings independently", async () => {
	const v = Version.DRAFT_07;
	const { subscriber, ok, settle } = announceHarness(v);
	const synced = (prefix: bigint) => subscriber.announce({ status: "synced", prefix });
	const child = subscriber.wireRoutes(Path.from("room/a/x"));
	await ok();
	const parent = subscriber.wireRoutes(Path.from("room/a"));
	await settle();
	const sibling = subscriber.wireRoutes(Path.from("room/a!"));
	// The first snapshot ends while the peer is replacing it with its parent.
	await synced(0n);
	expect(child.synced.peek()).toBe(false);
	await ok();
	await ok();
	const duplicate = subscriber.wireRoutes(Path.from("room/a/x"));
	await synced(2n);
	expect(sibling.synced.peek()).toBe(true);
	for (const reader of [parent, child, duplicate]) expect(reader.synced.peek()).toBe(false);
	await synced(1n);
	for (const reader of [parent, child, duplicate]) expect(reader.synced.peek()).toBe(true);
	for (const reader of [parent, child, duplicate, sibling]) reader.close();
	subscriber.close();
});

test("a grant widened during an edit waits for a subsequent acknowledgement", async () => {
	const grant = new Signal<Grant | undefined>({
		publish: new Path.Prefixes(),
		subscribe: Path.Prefixes.parse(["a"]),
	});
	const { subscriber, ok, settle } = announceHarness(Version.DRAFT_07, 1n, grant);
	const all = subscriber.wireRoutes();
	await settle();
	grant.set({ publish: new Path.Prefixes(), subscribe: Path.Prefixes.parse(["a", "b"]) });
	const b = subscriber.wireRoutes(Path.from("b"));
	const a = subscriber.wireRoutes(Path.from("a"));
	await ok();
	await subscriber.announce({ status: "synced", prefix: 0n });
	expect(a.synced.peek()).toBe(true);
	for (const reader of [all, b]) expect(reader.synced.peek()).toBe(false);
	await ok();
	for (const reader of [all, a, b]) {
		expect(reader.synced.peek()).toBe(true);
		reader.close();
	}
	subscriber.close();
});

test("a grant narrowed back during an edit releases the readers its widening held", async () => {
	const subscribe = (...paths: string[]): Grant => ({
		publish: new Path.Prefixes(),
		subscribe: Path.Prefixes.parse(paths),
	});
	const grant = new Signal<Grant | undefined>(subscribe("a"));
	const { subscriber, ok, settle } = announceHarness(Version.DRAFT_07, 1n, grant);
	const all = subscriber.wireRoutes();
	await settle();
	grant.set(subscribe("a", "b"));
	const b = subscriber.wireRoutes(Path.from("b"));
	const a = subscriber.wireRoutes(Path.from("a"));
	await ok();
	await subscriber.announce({ status: "synced", prefix: 0n });
	for (const reader of [all, b]) expect(reader.synced.peek()).toBe(false);
	// Nothing new can arrive once `b` is gone again, so they sync before the edit in flight answers.
	grant.set(subscribe("a"));
	await settle();
	for (const reader of [all, a, b]) {
		expect(reader.synced.peek()).toBe(true);
		reader.close();
	}
	subscriber.close();
});

// The peer answers a prefix wider than our grant region by region, so a region the grant gains
// under a prefix already asked for is sent without a new prefix: the subscriber edits nothing, and
// a reader overlapping the region, synced or not, waits for that edit's answer, which follows the
// region's claims. A reader the region misses stays synced, and so does every reader on a narrowing.
test("a lite-07 region granted under a wider prefix syncs at the next answer", async () => {
	const v = Version.DRAFT_07;
	const subscribe = (...paths: string[]): Grant => ({
		publish: new Path.Prefixes(),
		subscribe: Path.Prefixes.parse(paths),
	});
	const grant = new Signal<Grant | undefined>(subscribe("a"));
	const { subscriber, send, ok, settle } = announceHarness(v, 1n, grant);
	const everything = subscriber.wireRoutes();
	const a = subscriber.wireRoutes(Path.from("a"));
	await settle();
	await ok();
	await send((w) => encodeAnnounceBroadcast(w, { status: "synced", prefix: 0n }, v));
	await settle();
	expect(everything.synced.peek()).toBe(true);
	expect(a.synced.peek()).toBe(true);

	grant.set(subscribe("a", "b"));
	const b = subscriber.wireRoutes(Path.from("b"));
	await settle();
	expect(b.synced.peek()).toBe(false);
	// The whole tree holds `b`, which may already be in the peer's answer; `a` cannot gain from it.
	expect(everything.synced.peek()).toBe(false);
	expect(a.synced.peek()).toBe(true);
	await send((w) => claimer(v)(w, Path.from("b/x"), { identity: Identity.random(), hops: [] }));
	await ok();
	expect(await b.next()).toMatchObject({ prefix: Path.from("b/x"), kind: "start" });
	expect(await everything.next()).toMatchObject({ prefix: Path.from("b/x"), kind: "start" });
	// Synced once each reader asks past the region's claim.
	void b.next();
	void everything.next();
	await settle();
	expect(b.synced.peek()).toBe(true);
	expect(everything.synced.peek()).toBe(true);

	// A narrowing shows nothing new: every reader stays synced.
	grant.set(subscribe("a"));
	await settle();
	expect(everything.synced.peek()).toBe(true);
	expect(a.synced.peek()).toBe(true);

	const duplicate = subscriber.wireRoutes(Path.from("a"));
	await settle();
	expect(duplicate.synced.peek()).toBe(true);
	duplicate.close();
	a.close();
	b.close();
	everything.close();
	subscriber.close();
});

test("a lite-07 grant gaining a prefix no path can name keeps every reader synced", async () => {
	const v = Version.DRAFT_07;
	const subscribe = (...paths: string[]): Grant => ({
		publish: new Path.Prefixes(),
		subscribe: Path.Prefixes.parse(paths),
	});
	const grant = new Signal<Grant | undefined>(subscribe("a"));
	const { subscriber, send, ok, settle } = announceHarness(v, 1n, grant);
	const everything = subscriber.wireRoutes();
	await settle();
	await ok();
	await send((w) => encodeAnnounceBroadcast(w, { status: "synced", prefix: 0n }, v));
	await settle();
	expect(everything.synced.peek()).toBe(true);

	// Its escaped slashes count against the wire depth, so this covers nothing the peer could answer.
	grant.set(subscribe("a", `b${"\\/x".repeat(32)}`));
	await settle();
	expect(everything.synced.peek()).toBe(true);

	everything.close();
	subscriber.close();
});

// Readers too many to ask for one by one are asked for at the root. A grant change that shows more
// within it, though within no reader's prefix, still sends an edit: a reader arriving there before
// its answer waits for it, since the peer may already have sent what the change shows.
test("a lite-07 grant change under a coarsened ask holds the readers that arrive", async () => {
	const v = Version.DRAFT_07;
	const grant = (...prefixes: string[]): Grant => ({
		publish: new Path.Prefixes(),
		subscribe: Path.Prefixes.parse(prefixes),
	});
	const signal = new Signal<Grant | undefined>(grant("a"));
	const { subscriber, send, ok, settle } = announceHarness(v, 1n, signal);
	const readers = Array.from({ length: 17 }, (_, i) => subscriber.wireRoutes(Path.from(`a/${i}${"x".repeat(4000)}`)));
	// The burst is coarsened to one request for the root.
	await settle();
	await ok();
	await send((w) => encodeAnnounceBroadcast(w, { status: "synced", prefix: 0n }, v));
	await settle();
	expect(readers.every((reader) => reader.synced.peek())).toBe(true);

	signal.set(grant("a", "b"));
	// Noticed before the reader arrives, while no reader's prefix holds `b`.
	await settle();
	const b = subscriber.wireRoutes(Path.from("b"));
	await settle();
	expect(b.synced.peek()).toBe(false);
	await ok();
	await settle();
	expect(b.synced.peek()).toBe(true);

	b.close();
	for (const reader of readers) reader.close();
	subscriber.close();
});

// A claim whose path cannot be resolved lies in a prefix this side cannot name, so removing
// another prefix leaves it for the peer to end by its id.
test("a lite-07 unresolved claim outlives another prefix's removal", async () => {
	const v = Version.DRAFT_07;
	const { subscriber, send, ok, settle, sessionEnded } = announceHarness(v);
	const a = subscriber.wireRoutes(Path.from("a"));
	await settle();
	await ok();
	const b = subscriber.wireRoutes(Path.from("b"));
	await settle();
	await ok();

	// A base and a rest that each fit a path, and together do not.
	const long = "x".repeat(Path.MAX_BYTES - 8);
	const start = (suffix: Path.Valid, pathBase?: { distance: bigint; keep: number }) =>
		send((w) =>
			encodeAnnounceBroadcast(
				w,
				{ status: "start", suffix, pathBase, identity: Identity.random(), claim: ownClaim(0n) },
				v,
			),
		);
	await start(Path.from(`a/${long}`));
	await start(Path.from(long), { distance: 1n, keep: 2 });

	b.close();
	await settle();
	await ok();
	const end = () => send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: 1n, lost: false }, v));
	await end();
	expect(a.closed.peek()).toBeUndefined();
	// That retired the id, so naming it again is the violation.
	await end();
	expect((await sessionEnded())?.closeCode).toBe(SessionCode.ProtocolViolation);

	a.close();
	subscriber.close();
});

// A claim is charged the bytes of the path it resolves to, not of the message: a few bytes naming
// a base past the session's byte budget close the session, and an ended claim gives its bytes back.
test("a lite-07 claim is charged the bytes of its resolved path", async () => {
	const v = Version.DRAFT_07;
	const { subscriber, send, ok, settle, sessionEnded } = announceHarness(v, 1n, undefined, {
		...LIMITS,
		announceBytes: 100,
	});
	const a = subscriber.wireRoutes(Path.from("a"));
	await settle();
	await ok();

	const long = Path.from(`a/${"x".repeat(60)}`);
	const start = (suffix: Path.Valid, pathBase?: { distance: bigint; keep: number }) =>
		send((w) =>
			encodeAnnounceBroadcast(
				w,
				{ status: "start", suffix, pathBase, identity: Identity.random(), claim: ownClaim(0n) },
				v,
			),
		);
	const end = (id: bigint) => send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id, lost: false }, v));
	for (const id of [0n, 1n, 2n]) {
		await start(long);
		await end(id);
	}
	await start(long);
	// Keeps both segments of the claim before it and adds one: three bytes on the wire for 64.
	await expect(start(Path.from("y"), { distance: 1n, keep: 2 })).rejects.toThrow("too many announced path bytes");
	expect((await sessionEnded())?.closeCode).toBe(SessionCode.TooManyRequests);

	a.close();
	subscriber.close();
});

// A replaced prefix served everything consumed beneath it, so those paths subscribe fresh too,
// whether the replacement arrives as a lite-07 restart or as an end then a start.
test.each([
	["a lite-07 restart", Version.DRAFT_07],
	["an end then a start", Version.DRAFT_06],
] as const)("%s of a prefix stops sharing what was consumed beneath it", async (_, version) => {
	const { subscriber, send, ok, settle } = announceHarness(version);
	const announced = subscriber.wireRoutes();
	await settle();
	const pool = Path.from("pool");
	const job = Path.from("pool/job");

	await ok();
	await send((w) => claimer(version)(w, pool, { identity: named(version, "a"), hops: [PUBLISHER_A] }));
	expect(await announced.next()).toMatchObject({ prefix: pool, kind: "start" });
	const held = subscriber.consume(job);

	if (version === Version.DRAFT_07) {
		await send(async (w) => {
			await claimer(version)(w, pool, { identity: named(version, "b"), hops: [] });
			await encodeAnnounceBroadcast(w, { status: "endedId", id: 0n }, version);
		});
		expect(await announced.next()).toMatchObject({ prefix: pool, kind: "restart" });
	} else {
		await send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: 0n }, version));
		expect(await announced.next()).toMatchObject({ prefix: pool, kind: "end" });
		await send((w) => encodeAnnounceBroadcast(w, { status: "active", suffix: pool, hops: [PUBLISHER_B] }, version));
		expect(await announced.next()).toMatchObject({ prefix: pool, kind: "start" });
	}

	const fresh = subscriber.consume(job);
	expect(fresh.closed).not.toBe(held.closed);
	expect(held.closed.peek()).toBeUndefined();

	fresh.close();
	held.close();
	announced.close();
	subscriber.close();
});

test("an update that re-prices the same publisher emits the new route", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_06));
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [PUBLISHER_A] },
			Version.DRAFT_06,
		),
	);
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("room"),
		kind: "start",
		// The advertised cost plus this link's 1.
		route: { hops: [PUBLISHER_A, PEER], cost: 1n },
	});

	await send((w) =>
		encodeAnnounceBroadcast(w, { status: "update", id: 0n, hops: [PUBLISHER_A], cost: 4n }, Version.DRAFT_06),
	);
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("room"),
		kind: "update",
		route: { hops: [PUBLISHER_A, PEER], cost: 5n },
	});

	announced.close();
	subscriber.close();
});

test("a lite-05 duplicate announce follows the same update rule", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_05);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_05));
	const active = (hops: Hop[]) => (w: Writer) =>
		encodeAnnounceBroadcast(w, { status: "active", suffix: Path.from("room"), hops }, Version.DRAFT_05);

	await send(active([PUBLISHER_A]));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "start" });

	// On lite-05 an update travels as a duplicate ANNOUNCE rather than its own message.
	await send(active([PUBLISHER_A]));
	await send(active([PUBLISHER_B]));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "update" });

	announced.close();
	subscriber.close();
});

// A responder that withholds its Hop ID sends the reserved 0, and an empty chain means it
// originated the path itself, so the advertisement names nobody. An update of it is a reprice
// that updates in place and keeps the shared broadcast, as does one that names a publisher.
test("an update from an unidentified publisher updates in place", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();
	const room = Path.from("room");

	await send((w) => new AnnounceOk(UNKNOWN_HOP, 0).encode(w, Version.DRAFT_06));
	await send((w) => encodeAnnounceBroadcast(w, { status: "active", suffix: room, hops: [] }, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "start" });
	const held = subscriber.consume(room);

	await send((w) => encodeAnnounceBroadcast(w, { status: "update", id: 0n, hops: [], cost: 4n }, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "update" });
	expect(subscriber.consume(room).closed).toBe(held.closed);

	// Naming a publisher changes the route, not the broadcast.
	await send((w) => encodeAnnounceBroadcast(w, { status: "update", id: 0n, hops: [PUBLISHER_A] }, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "update" });
	expect(subscriber.consume(room).closed).toBe(held.closed);

	announced.close();
	subscriber.close();
});

// Encode PROBE messages the way a publisher would, so the subscriber's own loop
// decodes them.
async function probeBytes(probes: Probe[], version: Version): Promise<Uint8Array> {
	const chunks: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
		version,
	);
	for (const probe of probes) await probe.encode(writer, version);
	writer.close();
	await writer.closed;

	const total = chunks.reduce((sum, c) => sum + c.byteLength, 0);
	const out = new Uint8Array(total);
	let offset = 0;
	for (const c of chunks) {
		out.set(c, offset);
		offset += c.byteLength;
	}
	return out;
}

/**
 * Drive `Subscriber.runProbe` over a canned script and return what the probe signal
 * held once the last message had been applied.
 *
 * Snapshotted before the stream is closed: `runProbe`'s `finally` blanks the signal
 * on exit, so reading afterwards would report `{}` no matter what the loop did. The
 * wait keys off the final message's bitrate, so give the script a distinct one.
 */
async function runProbeScript(version: Version, probes: Probe[], initial: ProbeStats = {}): Promise<ProbeStats> {
	let readableController!: ReadableStreamDefaultController<Uint8Array>;
	const quic = fakeTransport({
		createBidirectionalStream: async () => ({
			readable: new ReadableStream<Uint8Array>({ start: (controller) => (readableController = controller) }),
			writable: new WritableStream<Uint8Array>(),
		}),
	});

	const signal = new Signal<ProbeStats>(initial);
	const subscriber = new Subscriber(quic, version, toHop(1n), signal);
	const running = subscriber.runProbe();

	await Promise.resolve();
	readableController.enqueue(await probeBytes(probes, version));

	const last = probes[probes.length - 1];
	while (signal.peek().estimatedRecvRate !== last.bitrate) await signal.changed();
	const snapshot = signal.peek();

	readableController.close();
	await running.catch(() => {});
	return snapshot;
}

// From lite-04 the RTT field is always on the wire and 0 explicitly means unknown, so
// an absent value is the publisher retracting a reading rather than declining to
// repeat it. Holding the old value would keep the jitter buffer adapting to a
// measurement the publisher had already withdrawn.
test("an RTT retraction clears the reading on lite-04+", async () => {
	const got = await runProbeScript(Version.DRAFT_05, [
		new Probe({ bitrate: 1_000_000, rtt: 40 }),
		new Probe({ bitrate: 2_000_000, rtt: undefined }),
	]);
	// The second bitrate proves the retracting message was applied, so an undefined
	// RTT here is the retraction landing rather than the loop never having run.
	expect(got.estimatedRecvRate).toBe(2_000_000);
	expect(got.rtt).toBeUndefined();
});

// lite-03's PROBE carries no RTT field at all, so an absent value there is "not
// carried" rather than a retraction, and a reading already on the signal must stand.
// Seeded rather than sent, because lite-03 has no way to put one on the wire.
test("lite-03 keeps an existing RTT, since its PROBE cannot carry one", async () => {
	const got = await runProbeScript(Version.DRAFT_03, [new Probe({ bitrate: 2_000_000 })], {
		rtt: Duration.millis(40),
	});
	expect(got.estimatedRecvRate).toBe(2_000_000);
	expect(got.rtt).toEqual(Duration.millis(40));
});

test("an announce skipped as a reflected loop still holds its path", async () => {
	// The subscriber's own origin, so a chain naming it reflects back through us.
	const SELF = 1n;
	const { subscriber, send, abortReason, sessionEnded, settle } = announceHarness(Version.DRAFT_06, SELF);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_06));

	// Announce id 0: the chain loops back through us, so it is skipped locally. The peer
	// numbered it regardless and still holds the path.
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [toHop(SELF)] },
			Version.DRAFT_06,
		),
	);
	await settle();

	// A second start for that path is one advertisement too many, whether or not we made
	// anything of the first. Accepting it is what let id 0's end retract this one's state.
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [PUBLISHER_A] },
			Version.DRAFT_06,
		),
	);

	await expect(announced.next()).rejects.toThrow("duplicate announce");
	// The peer has to hear about it: closing only our side would leave it announcing
	// into a stream nobody reads.
	expect(await abortReason()).toContain("duplicate announce");
	// The draft makes this session-fatal: resetting only the stream would let the peer
	// repeat the violation on the next one. The code has to say so too, or the peer reads
	// the default 0 as a clean close.
	expect((await sessionEnded())?.closeCode).toBe(SessionCode.ProtocolViolation);

	announced.close();
	subscriber.close();
});

test("an update replaces an announce that was skipped as a reflected loop", async () => {
	const SELF = 1n;
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06, SELF);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_06));

	// Skipped: the chain reflects back through us.
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [toHop(SELF)] },
			Version.DRAFT_06,
		),
	);
	await settle();

	// The id stays live, so the peer may update it into a route that is usable here.
	await send((w) => encodeAnnounceBroadcast(w, { status: "update", id: 0n, hops: [PUBLISHER_A] }, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "start" });

	// Retiring the id ends what the update attached, and nothing else.
	await send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: 0n }, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "end" });

	announced.close();
	subscriber.close();
});

test("retiring an id whose announce was skipped ends nothing", async () => {
	const SELF = 1n;
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06, SELF);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_06));

	// Id 0 for "room": skipped as a reflected loop.
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [toHop(SELF)] },
			Version.DRAFT_06,
		),
	);
	// Id 1 for a different path, which is routable.
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("lobby"), hops: [PUBLISHER_A] },
			Version.DRAFT_06,
		),
	);
	expect(await announced.next()).toMatchObject({ prefix: Path.from("lobby"), kind: "start" });

	// Retire the skipped one, then the live one. The first must surface nothing, so the
	// only end a consumer sees is "lobby".
	await send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: 0n }, Version.DRAFT_06));
	await send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: 1n }, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("lobby"), kind: "end" });

	announced.close();
	subscriber.close();
});

test("a draft-02 initial announcement can still be retracted", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_02);
	const announced = subscriber.wireRoutes();
	await settle();

	// ANNOUNCE_INIT carries the initial set. These are advertisements like any other, so
	// the peer may retract one later and the consumer has to hear about it.
	await send((w) => new AnnounceInit([Path.from("room")]).encode(w, Version.DRAFT_02));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "start" });

	await send((w) => encodeAnnounceBroadcast(w, { status: "ended", suffix: Path.from("room") }, Version.DRAFT_02));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "end" });

	announced.close();
	subscriber.close();
});

test("a duplicate start is reported even when its own route reflects", async () => {
	const SELF = 1n;
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06, SELF);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_06));

	// A first start we accept and surface.
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [PUBLISHER_A] },
			Version.DRAFT_06,
		),
	);
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "start" });

	// A second start for that path, carrying a route that loops back through us. Skipping
	// it must not pre-empt the violation: the peer sent two starts with no end between
	// them regardless of whether the second one's route was usable.
	await send((w) =>
		encodeAnnounceBroadcast(
			w,
			{ status: "active", suffix: Path.from("room"), hops: [toHop(SELF)] },
			Version.DRAFT_06,
		),
	);

	await expect(announced.next()).rejects.toThrow("duplicate announce");

	announced.close();
	subscriber.close();
});

test("a draft-02 initial set naming a path twice is refused", async () => {
	const { subscriber, send, abortReason, sessionEnded, settle } = announceHarness(Version.DRAFT_02);
	const announced = subscriber.wireRoutes();
	await settle();

	// One advertisement per path, and the initial set is advertisements. Two entries for
	// one path is the same violation as two ANNOUNCE_STARTs for it, which `start_announce`
	// already rejects on the Rust side.
	await send((w) => new AnnounceInit([Path.from("room"), Path.from("room")]).encode(w, Version.DRAFT_02));

	// Erroring the stream discards what it had already queued, so the consumer sees the
	// violation rather than the first entry followed by it.
	await expect(announced.next()).rejects.toThrow("duplicate announce");
	expect(await abortReason()).toContain("duplicate announce");
	// The draft makes this session-fatal: resetting only the stream would let the peer
	// repeat the violation on the next one. The code has to say so too, or the peer reads
	// the default 0 as a clean close.
	expect((await sessionEnded())?.closeCode).toBe(SessionCode.ProtocolViolation);

	announced.close();
	subscriber.close();
});

test("a violation on a very long path still ends the session", async () => {
	const SELF = 1n;
	const { subscriber, send, sessionEnded, settle } = announceHarness(Version.DRAFT_06, SELF);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_06));

	// The path is peer-supplied and lands in the close reason. WebTransport throws on a
	// reason over 1024 bytes of UTF-8, and `#runAnnounced` is launched with `void`, so an
	// unbounded reason would surface as an unhandled rejection with the session still up.
	const long = Path.from("x".repeat(2000));
	const active: AnnounceBroadcast = { status: "active", suffix: long, hops: [PUBLISHER_A] };
	await send((w) => encodeAnnounceBroadcast(w, active, Version.DRAFT_06));
	expect(await announced.next()).toMatchObject({ prefix: long, kind: "start" });

	await send((w) => encodeAnnounceBroadcast(w, active, Version.DRAFT_06));
	await expect(announced.next()).rejects.toThrow("duplicate announce");

	const info = await sessionEnded();
	expect(info?.closeCode).toBe(SessionCode.ProtocolViolation);
	expect(new TextEncoder().encode(info?.reason ?? "").byteLength).toBeLessThanOrEqual(1024);
});

test.each([Version.DRAFT_02, Version.DRAFT_06])(
	"version %p refuses a suffix that only the interest prefix pushes past the path limit",
	async (version) => {
		const { subscriber, send, sessionEnded, settle } = announceHarness(version);
		// Each half fits on the wire alone; the joined path is one byte over.
		const half = Path.from("x".repeat(Path.MAX_BYTES / 2));
		const announced = subscriber.wireRoutes(half);
		await settle();

		if (version === Version.DRAFT_02) {
			await send((w) => new AnnounceInit([half]).encode(w, version));
		} else {
			await send((w) => new AnnounceOk(PEER, 0).encode(w, version));
			const active: AnnounceBroadcast = { status: "active", suffix: half, hops: [PUBLISHER_A] };
			await send((w) => encodeAnnounceBroadcast(w, active, version));
		}

		await expect(announced.next()).rejects.toThrow(`path exceeds ${Path.MAX_BYTES} bytes`);
		expect((await sessionEnded())?.closeCode).toBe(SessionCode.ProtocolViolation);

		announced.close();
		subscriber.close();
	},
);

test("a draft-04 duplicate start is a violation, not an update", async () => {
	// Pre-lite-05 has no replacement idiom, so a second ANNOUNCE_START for a live path is
	// the same violation lite-06 treats it as. Only lite-05, where the duplicate *is* the
	// update, is exempt. The Rust loop routes every other version through `start_announce`,
	// which rejects it.
	const { subscriber, send, sessionEnded, settle } = announceHarness(Version.DRAFT_04);
	const announced = subscriber.wireRoutes();
	await settle();

	const active: AnnounceBroadcast = { status: "active", suffix: Path.from("room"), hops: [PUBLISHER_A] };
	await send((w) => encodeAnnounceBroadcast(w, active, Version.DRAFT_04));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "start" });

	await send((w) => encodeAnnounceBroadcast(w, active, Version.DRAFT_04));

	// Session first: it is the bounded assertion, so a version that treats this as an
	// update fails here in 250ms instead of hanging on a rejection that never comes.
	expect((await sessionEnded())?.closeCode).toBe(SessionCode.ProtocolViolation);
	await expect(announced.next()).rejects.toThrow("duplicate announce");
});

test("a draft-05 duplicate start is still an update", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_05);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_05));

	const active: AnnounceBroadcast = { status: "active", suffix: Path.from("room"), hops: [PUBLISHER_A] };
	await send((w) => encodeAnnounceBroadcast(w, active, Version.DRAFT_05));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "start" });

	// Same publisher over a new route: transparent, and emphatically not an error.
	await send((w) => encodeAnnounceBroadcast(w, active, Version.DRAFT_05));

	// A different publisher surfaces as an update, which is what proves the reroute above passed.
	const replaced: AnnounceBroadcast = { status: "active", suffix: Path.from("room"), hops: [PUBLISHER_B] };
	await send((w) => encodeAnnounceBroadcast(w, replaced, Version.DRAFT_05));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "update" });

	announced.close();
	subscriber.close();
});

// Mirrors the Rust `an_unknown_announce_type_keeps_the_stream`.
test("an unknown announce type between starts keeps the stream", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();

	const start = (suffix: string) => (w: Writer) =>
		encodeAnnounceBroadcast(w, { status: "active", suffix: Path.from(suffix), hops: [] }, Version.DRAFT_06);
	await send((w) => new AnnounceOk(PEER, 2).encode(w, Version.DRAFT_06));
	await send(start("a"));
	// An unknown announce type with an empty body, which decodes as skipped.
	await send((w) => w.write(new Uint8Array([0x3f, 0x00])));
	await send(start("b"));

	expect(await announced.next()).toMatchObject({ prefix: Path.from("a"), kind: "start" });
	expect(await announced.next()).toMatchObject({ prefix: Path.from("b"), kind: "start" });

	announced.close();
	subscriber.close();
});

interface FakeStream {
	inbound: ReadableStreamDefaultController<Uint8Array>;
	// The subscriber's writes as they arrive, so a decoder can wait for a whole message.
	outbound: ReadableStream<Uint8Array>;
	// Resolves once the subscriber waits on a read the test has not answered.
	reading: Promise<void>;
	aborted: Promise<unknown>;
	// Resolves once the subscriber cancels its read half (STOP_SENDING).
	cancelled: Promise<unknown>;
	// Resolves once the subscriber FINs its side.
	finished: Promise<void>;
	// Resolves on the first write, even if it stalls.
	writing: Promise<void>;
	// Every chunk the subscriber wrote.
	written: Uint8Array[];
	// Hands the stream to the subscriber, for an open the session was told to park.
	release: () => void;
	// Fails every later write with `reason`, as a peer's STOP_SENDING does. Resolves on the first.
	stop: (reason: unknown) => Promise<void>;
}

// A session whose streams the test answers by hand and that never fails them on its own, so
// only Subscriber.close() can end a wait. Opens numbered in `park` wait for `release()`, and
// writes to those numbered in `stall` never get credit.
function fakeSession(park: number[] = [], stall: number[] = []) {
	const streams: FakeStream[] = [];
	const count = new Signal(0);
	async function opened(index: number): Promise<FakeStream> {
		while (streams.length <= index) await count.changed();
		return streams[index];
	}
	const closes: (WebTransportCloseInfo | undefined)[] = [];
	const quic = fakeTransport({
		close: (info?: WebTransportCloseInfo) => void closes.push(info),
		createBidirectionalStream: () => {
			let inbound!: ReadableStreamDefaultController<Uint8Array>;
			let sent!: ReadableStreamDefaultController<Uint8Array>;
			const outbound = new ReadableStream<Uint8Array>({ start: (controller) => (sent = controller) });
			let onRead!: () => void;
			let onAbort!: (reason: unknown) => void;
			let onCancel!: (reason: unknown) => void;
			let onFinish!: () => void;
			let onWrite!: () => void;
			let release!: () => void;
			let stopped: { reason: unknown; refused: () => void } | undefined;
			const reading = new Promise<void>((resolve) => (onRead = resolve));
			const aborted = new Promise<unknown>((resolve) => (onAbort = resolve));
			const cancelled = new Promise<unknown>((resolve) => (onCancel = resolve));
			const finished = new Promise<void>((resolve) => (onFinish = resolve));
			const writing = new Promise<void>((resolve) => (onWrite = resolve));
			const stalled = stall.includes(streams.length);
			// No high water mark, so pull() means the subscriber is blocked on a read.
			const readable = new ReadableStream<Uint8Array>(
				{
					start: (controller) => {
						inbound = controller;
					},
					pull: () => onRead(),
					cancel: (reason) => onCancel(reason),
				},
				{ highWaterMark: 0 },
			);
			const written: Uint8Array[] = [];
			const writable = new WritableStream<Uint8Array>({
				write: (chunk) => {
					if (stopped) {
						stopped.refused();
						return Promise.reject(stopped.reason);
					}
					const copy = new Uint8Array(chunk);
					written.push(copy);
					sent.enqueue(copy);
					onWrite();
					return new Promise<void>((resolve) => {
						if (stalled) return;
						// Transport credit can arrive in a task, outside the microtask queue.
						const channel = new MessageChannel();
						channel.port1.onmessage = () => {
							channel.port1.close();
							channel.port2.close();
							resolve();
						};
						channel.port2.postMessage(null);
					});
				},
				close: () => {
					sent.close();
					onFinish();
				},
				abort: (reason) => {
					sent.error(reason);
					onAbort(reason);
				},
			});
			const opened = new Promise<WebTransportBidirectionalStream>(
				(resolve) => (release = () => resolve({ readable, writable })),
			);
			if (!park.includes(streams.length)) release();
			const stop = (reason: unknown) =>
				new Promise<void>((refused) => {
					stopped = { reason, refused };
				});
			streams.push({ inbound, outbound, reading, aborted, cancelled, finished, writing, written, release, stop });
			count.set(streams.length);
			return opened;
		},
	});
	return { quic, streams, opened, closes };
}

async function answerTrackInfo(
	stream: FakeStream,
	version: Version = Version.DRAFT_05,
	timescale?: number,
): Promise<void> {
	const chunks: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
		version,
	);
	await new TrackInfo({ timescale }).encode(writer, version);
	for (const chunk of chunks) stream.inbound.enqueue(chunk);
	stream.inbound.close();
}

function expectCut(err: unknown, cause: Error | undefined) {
	if (cause) {
		expect(err).toBe(cause);
	} else {
		// A deliberate close cuts it off as the peer's clean close would.
		expect(err).toBeInstanceOf(SessionError);
		expect((err as SessionError).code).toBe(SessionCode.Cancel);
	}
}

// A publisher that never answers holds each setup stage of a fetch until the subscriber closes. The
// stream that stage opened is reset; one still waiting to open leaves the line, so the stream
// admitted for it later goes unused to the next open.
test.each([
	["the TRACK_INFO", "track", undefined],
	["the SUBSCRIBE", "fetch", undefined],
	["the SUBSCRIBE, on a session error", "fetch", new Error("session died")],
	["a stream slot for the SUBSCRIBE", "open", undefined],
] as const)("closing the subscriber rejects a fetch waiting on %s", async (_, stage, cause) => {
	const { quic, streams, opened } = fakeSession(stage === "open" ? [1] : []);
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));

	let settled = false;
	const fetch = subscriber.fetchGroup(Path.from("room"), "video", 0n).then(
		() => {
			settled = true;
			return undefined;
		},
		(err: unknown) => {
			settled = true;
			return err;
		},
	);

	await opened(0);
	if (stage === "track") {
		await streams[0].reading;
	} else {
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		await opened(1);
		if (stage === "fetch") await streams[1].reading;
	}
	expect(settled).toBe(false);

	subscriber.close(cause);
	expectCut(await fetch, cause);

	const stuck = streams[stage === "track" ? 0 : 1];
	stuck.release();
	if (stage === "open") {
		await drainReactions();
		expect(stuck.written).toEqual([]);
		return;
	}
	// The TRACK stream is reset; the SUBSCRIBE, already finished, is stopped.
	await (stage === "track" ? stuck.aborted : stuck.cancelled);
});

// An unanswered setup waits as long as it is wanted. Once its last subscriber leaves it is over: its
// TRACK stream is reset along with the SUBSCRIBE sent beside it,
// and the subscription is not registered again.
test.each([
	["lite-05 subscribe waiting on the TRACK_INFO", Version.DRAFT_05],
	["lite-06 subscribe waiting on the TRACK_INFO", Version.DRAFT_06],
	["lite-07 subscribe waiting on the TRACK_INFO", Version.DRAFT_07],
] as const)("a %s abandoned before its answer leaves nothing behind", async (_, version) => {
	const clock = manual();
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	try {
		const track = subscriber.consume(Path.from("room")).track("video").subscribe();
		await opened(0);
		await streams[0].reading;

		await clock.advance(Duration.millis(3_600_000));
		expect(track.closed.peek()).toBeUndefined();
		track.close();

		await streams[0].aborted;
		await streams[1].aborted;
		expect(streams.length).toBe(2);

		// A GROUP for a forgotten id is ignored without touching its stream.
		const touched: PropertyKey[] = [];
		const reader = new Proxy({} as Reader, {
			get: (_, key) => {
				touched.push(key);
				return () => {};
			},
		});
		await subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), reader);
		expect(touched).toEqual([]);
	} finally {
		subscriber.close();
		warn.mockRestore();
	}
});

// Waiting for a stream slot is waiting its turn: the SUBSCRIBE goes out once credit returns,
// however long that takes.
test("a lite subscribe waiting on a stream slot for the SUBSCRIBE outlasts the deadline", async () => {
	const clock = manual();
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const { quic, streams, opened } = fakeSession([1]);
	const subscriber = new Subscriber(quic, Version.DRAFT_05, toHop(1n));
	try {
		const track = subscriber.consume(Path.from("room")).track("video").subscribe();
		await opened(0);
		await streams[0].reading;
		await answerTrackInfo(streams[0]);
		await opened(1);

		await clock.advance(Duration.millis(3_600_000));
		expect(track.closed.peek()).toBeUndefined();

		streams[1].release();
		await streams[1].reading;
		expect(streams[1].written).not.toEqual([]);
	} finally {
		subscriber.close();
		warn.mockRestore();
	}
});

// A SUBSCRIBE given up while it waits for a stream slot leaves the line: the stream admitted
// for it goes unused to the next open, rather than being reset.
test("a lite SUBSCRIBE open given up leaves its stream to the next open", async () => {
	const { quic, streams, opened } = fakeSession([1]);
	const subscriber = new Subscriber(quic, Version.DRAFT_05, toHop(1n));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	try {
		// Closing the broadcast retires the setup while its SUBSCRIBE waits for a stream.
		const room = subscriber.consume(Path.from("room"));
		room.track("video").subscribe();
		await opened(0);
		await streams[0].reading;
		await answerTrackInfo(streams[0]);
		await opened(1);
		room.close();
		await drainReactions();
		streams[1].release();
		await drainReactions();
		expect(streams[1].written).toEqual([]);

		const other = subscriber.consume(Path.from("other"));
		other.track("video").subscribe();
		await streams[1].writing;
		other.close();
	} finally {
		subscriber.close();
		warn.mockRestore();
	}
});

// Leaving during SUBSCRIBE setup releases its TRACK bridge while the broadcast stays live.
test.each(["credit", "answer"] as const)("abandoning SUBSCRIBE during %s releases TRACK", async (stage) => {
	const { quic, streams, opened } = fakeSession(stage === "credit" ? [1] : []);
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const room = subscriber.consume(Path.from("room"));
	try {
		const video = room.track("video").subscribe();
		await opened(0);
		await streams[0].reading;
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		await opened(1);
		if (stage === "answer") await streams[1].reading;
		video.close();
		await drainReactions();
		if (stage === "credit") await streams[0].aborted;
		else await streams[0].finished;
		if (stage === "credit") {
			streams[1].release();
			await drainReactions();
			expect(streams[1].written).toEqual([]);
		}
		const audio = room.track("audio").subscribe();
		await (await opened(stage === "credit" ? 1 : 2)).writing;
		audio.close();
	} finally {
		room.close();
		subscriber.close();
		warn.mockRestore();
	}
});

// The last reader leaving gives the setup up while its TRACK stream still waits for a slot, so
// the stream admitted for it goes unused to the next open.
test("a lite subscribe whose readers leave while it waits for a stream gives up the wait", async () => {
	const { quic, streams, opened } = fakeSession([0]);
	const subscriber = new Subscriber(quic, Version.DRAFT_05, toHop(1n));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const room = subscriber.consume(Path.from("room"));
	try {
		const video = room.track("video").subscribe();
		await opened(0);
		video.close();
		await drainReactions();
		streams[0].release();
		await drainReactions();
		expect(streams[0].written).toEqual([]);

		const audio = room.track("audio").subscribe();
		await streams[0].writing;
		audio.close();
	} finally {
		room.close();
		subscriber.close();
		warn.mockRestore();
	}
});

// A SUBSCRIBE write blocked on flow control may never let the setup settle, so abandonment
// lets go of the held TRACK stream without waiting for it.
test("a lite subscribe abandoned while its SUBSCRIBE write stalls closes its TRACK stream", async () => {
	const clock = manual();
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const { quic, streams, opened } = fakeSession([], [1]);
	const subscriber = new Subscriber(quic, Version.DRAFT_05, toHop(1n));
	try {
		const track = subscriber.consume(Path.from("room")).track("video").subscribe();
		await opened(0);
		await streams[0].reading;
		await answerTrackInfo(streams[0]);
		await (await opened(1)).writing;

		await clock.advance(Duration.millis(3_600_000));
		expect(track.closed.peek()).toBeUndefined();
		track.close();
		await streams[0].finished;
	} finally {
		subscriber.close();
		warn.mockRestore();
	}
});

// On lite-05 and later a SUBSCRIBE goes out beside its TRACK, before the TRACK_INFO, and accepting
// the info sends no SUBSCRIBE_UPDATE even when the publisher keeps groups fresh for less than the
// subscriber waits.
test.each(
	[Version.DRAFT_05, Version.DRAFT_06, Version.DRAFT_07].flatMap((version) =>
		[false, true].map((forced) => ({ name: versionName(version), version, forced })),
	),
)("$name: a subscribe goes out with its track (forced yields: $forced)", async ({ version, forced }) => {
	const yielding = forced ? spyOn(Budget.prototype, "poll").mockImplementation(() => yieldNow()) : undefined;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe(withMax({ priority: 3, delay: { max: Duration.millis(10_000) } }));
	try {
		await opened(0);
		await streams[0].reading;
		const sent = new Reader(undefined, new Uint8Array(Buffer.concat(streams[0].written)), version);
		expect(await sent.u53()).toBe(StreamId.Track);
		const request = await opened(1);
		const subscribe = new Reader(request.outbound, undefined, version);
		expect(await subscribe.u53()).toBe(StreamId.Subscribe);
		// Reading the request waits for its body without needing TRACK_INFO first.
		const msg = await Subscribe.decode(subscribe, version);
		// Lite-07 carries the max on the live join, and earlier lite as the one Subscriber Max Age.
		const maxAge = version === Version.DRAFT_07 ? null : 10_000;
		expect([msg.id, msg.track, msg.priority, msg.maxDelay]).toEqual([0n, "video", 3, maxAge]);
		if (version === Version.DRAFT_07) expect(msg.ranges?.map((range) => range.start?.live?.max)).toEqual([10_000]);

		const chunks: Uint8Array[] = [];
		const writer = new Writer(
			new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
			version,
		);
		await new TrackInfo({ timescale: 1000, maxAge: 1000 }).encode(writer, version);
		for (const chunk of chunks) streams[0].inbound.enqueue(chunk);
		await track.info();
		await request.reading;
		// An explicit change orders after any update caused by TRACK_INFO, even if its encoding yields.
		track.update(withMax({ priority: 4, delay: { max: Duration.millis(10_000) } }));
		const update = await SubscribeUpdate.decode(subscribe, version);
		// Lite-07 retunes each range to the new priority.
		const priority = version === Version.DRAFT_07 ? update.retune?.[0]?.[1].priority : update.priority;
		expect([priority, update.maxDelay]).toEqual([4, maxAge]);
		track.close();
		if (version === Version.DRAFT_07) await request.aborted;
		else expect(await subscribe.done()).toBe(true);
	} finally {
		track.close();
		subscriber.close();
		yielding?.mockRestore();
	}
});

// Lite-07 asks each range at its own priority and order, and changing one range's priority retunes
// that range alone in place. Mirrors the Rust `each_range_carries_its_own_policy`.
test("lite-07: each range carries its own policy, retuned alone", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const live = { start: { live: { min: null, max: Duration.ZERO } }, priority: 7 } as const;
	const history = { start: 0n, end: 9n, priority: -2, order: "ascending" } as const;
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe({ ranges: [live, history] });
	try {
		await opened(0);
		await streams[0].reading;
		const request = await opened(1);
		const subscribe = new Reader(request.outbound, undefined, version);
		expect(await subscribe.u53()).toBe(StreamId.Subscribe);
		const chunks: Uint8Array[] = [];
		const writer = new Writer(
			new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
			version,
		);
		await new TrackInfo({ timescale: 1000, maxAge: 1000 }).encode(writer, version);
		for (const chunk of chunks) streams[0].inbound.enqueue(chunk);
		const msg = await Subscribe.decode(subscribe, version);
		// In the aggregate's order, history before live joins.
		const policies = (msg.ranges ?? []).map((range) => [range.priority ?? 0, range.order ?? "descending"]);
		expect(policies).toEqual([
			[-2, "ascending"],
			[7, "descending"],
		]);
		// The subscription as a whole, as a wire without a policy per range would carry it.
		expect([msg.priority, msg.order]).toEqual([7, "descending"]);

		await track.info();
		await request.reading;
		track.update({ ranges: [live, { ...history, priority: 9 }] });
		const update = await SubscribeUpdate.decode(subscribe, version);
		expect([update.ranges, update.remove]).toEqual([[], []]);
		expect(update.retune).toEqual([[0n, { priority: 9, order: "ascending", max: null }]]);
	} finally {
		track.close();
		subscriber.close();
	}
});

// A GROUP that beats its subscription's TRACK_INFO waits unread for it, then is read with it.
test("a group that beats its track info waits for it", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	// History, which places without waiting on the publisher to answer a live join.
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe({ ranges: [{}] });
	try {
		await opened(0);
		await (await opened(1)).writing;
		const touched: PropertyKey[] = [];
		const stream = await groupStream(0, version);
		const reader = new Proxy(stream, {
			get: (target, key) => {
				touched.push(key);
				const value = Reflect.get(target, key, target);
				return typeof value === "function" ? value.bind(target) : value;
			},
		});
		const receiving = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), reader);
		await drainReactions();
		expect(touched).toEqual([]);

		await answerTrackInfo(streams[0], version, 1000);
		await receiving;
		const group = await track.recvGroup();
		expect(group?.start).toBe(0n);
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([0]));
	} finally {
		track.close();
		subscriber.close();
	}
});

// Group streams for groups 0 to `count`, all handed to subscription `subscribe` at once.
async function parkGroups(subscriber: Subscriber, subscribe: bigint, count: number) {
	const streams = await Promise.all(Array.from({ length: count }, () => groupStream(0)));
	const running = streams.map((stream, key) =>
		subscriber.runGroup(new Group({ subscribe, key: BigInt(key) }), stream),
	);
	return { running: Promise.all(running) };
}

test("as many groups as may wait for a track info all deliver", async () => {
	const version = Version.DRAFT_07;
	const { quic, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe({ ranges: [{}] });
	try {
		const info = await opened(0);
		await (await opened(1)).writing;
		const { running } = await parkGroups(subscriber, 0n, MAX_RUNS);
		await answerTrackInfo(info, version, 1000);
		const keys = new Set<bigint>();
		while (keys.size < MAX_RUNS) {
			const group = await track.recvGroup();
			if (!group) break;
			keys.add(group.start);
			group.close();
		}
		expect(keys.size).toBe(MAX_RUNS);
		await running;
	} finally {
		track.close();
		subscriber.close();
	}
});

test("a fetch fails once too many groups wait for its track info", async () => {
	const { quic, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	try {
		const fetched = subscriber.fetchGroup(Path.from("room"), "video", 0n).catch((err: unknown) => err);
		const info = await opened(0);
		await info.reading;
		const { running } = await parkGroups(subscriber, 0n, MAX_RUNS + 1);
		await running;
		expect(await fetched).toMatchObject({ message: "too many groups before TRACK_INFO" });
		await info.aborted;
	} finally {
		subscriber.close();
	}
});

// A group's first lite-07 FRAME: the payload size plus one, then the first `sent` bytes of the
// payload. Its timestamp is the group's start, so it carries no delta.
function liteFrame(payload: Uint8Array, sent = payload.byteLength): Promise<Uint8Array> {
	return Writer.collect(Version.DRAFT_07, async (w) => {
		await w.u53(payload.byteLength + 1);
		if (sent > 0) await w.write(payload.subarray(0, sent));
	});
}

// A group stream the test feeds by hand, and resets with a code of its choosing.
function handStream(version: Version) {
	let controller!: ReadableStreamDefaultController<Uint8Array>;
	let stopped: Error | undefined;
	const readable = new ReadableStream<Uint8Array>({
		start: (c) => {
			controller = c;
		},
		cancel: (reason) => {
			stopped = fromTransport(reason);
		},
	});
	return {
		stopped: () => stopped,
		reader: new Reader(readable, undefined, version),
		write: (chunk: Uint8Array) => controller.enqueue(chunk),
		finish: () => controller.close(),
		reset: (code: StreamCode) => controller.error(toTransport(code, "reset")),
		error: (err: Error) => controller.error(err),
	};
}

// Answers a lite-07 one-shot fetch's SUBSCRIBE `id` on `request` at group `key`, and opens the Group
// Stream carrying it, which the test feeds by hand. `stopped` settles with what the subscriber stops it
// with.
async function deliver(subscriber: Subscriber, request: FakeStream, id = 0n, key = 0n, frameStart = 0) {
	const version = Version.DRAFT_07;
	await respond(request, version, [{ start: answer(version, key) }]);
	let controller!: ReadableStreamDefaultController<Uint8Array>;
	const stopped = Promise.withResolvers<Error>();
	const readable = new ReadableStream<Uint8Array>({
		start: (c) => {
			controller = c;
		},
		cancel: (reason) => stopped.resolve(fromTransport(reason)),
	});
	const running = subscriber.runGroup(
		new Group({ subscribe: id, key, frameStart }),
		new Reader(readable, undefined, version),
	);
	return {
		frame: async (payload: Uint8Array, sent?: number) => controller.enqueue(await liteFrame(payload, sent)),
		write: (chunk: Uint8Array) => controller.enqueue(chunk),
		finish: () => controller.close(),
		stopped: stopped.promise,
		running,
	};
}

test.each([
	{ declared: 1, end: false },
	{ declared: 3, end: true },
])(
	"lazy inflation stops the open Group Stream with WRONG_SIZE (declared $declared, GROUP_END $end)",
	async ({ declared, end }) => {
		const version = Version.DRAFT_07;
		const { quic, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const track = subscriber
			.consume(Path.from("room"))
			.track("video")
			.subscribe({ ranges: [{}] });
		try {
			const info = await opened(0);
			info.inbound.enqueue(
				await Writer.collect(version, (w) => new TrackInfo({ compress: true }).encode(w, version)),
			);
			info.inbound.close();
			const stream = await deliver(subscriber, await opened(1));
			const slice = new Encoder().frame(new Uint8Array([1, 2]));
			stream.write(
				await Writer.collect(version, async (w) => {
					await w.u53(slice.length + 1);
					await w.u53(declared);
					await w.write(slice);
					if (end) {
						await w.u53(0);
						await w.u53(1);
					}
				}),
			);
			const group = await track.recvGroup();
			await expect(group?.readFrame()).rejects.toMatchObject({ code: StreamCode.WrongSize });
			await stream.running;
			expect(await stream.stopped).toMatchObject({ code: StreamCode.WrongSize });
			group?.close();
		} finally {
			track.close();
			subscriber.close();
		}
	},
);

// A bare reader keeps the first verdict. A legacy drop carries no reset code.
test.each([
	{ name: "lite-06", version: Version.DRAFT_06, dropFirst: false },
	{ name: "lite-07", version: Version.DRAFT_07, dropFirst: false },
	{ name: "lite-06 drop first", version: Version.DRAFT_06, dropFirst: true },
])("$name: a group reset to make room ends", async ({ version, dropFirst }) => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 0n) }]);

		const first = handStream(version);
		const frame = hasLengthFirst(version)
			? await liteFrame(new Uint8Array([1]))
			: await Writer.collect(version, async (w) => {
					await w.u62(600n);
					await w.u53(1);
					await w.write(new Uint8Array([1]));
				});
		first.write(frame);
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 3n }), first.reader);
		const group = await track.recvGroup();
		expect(group?.start).toBe(3n);
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([1]));

		const drop = async () => {
			await respond(request, version, [{ drop: new SubscribeDrop({ start: 3n, end: 4n }) }]);
			await drainReactions();
		};
		if (dropFirst) await drop();
		first.reset(StreamCode.TooFarBehind);
		await running;
		const code = dropFirst ? StreamCode.Old : StreamCode.TooFarBehind;
		expect(await group?.closed).toMatchObject({ code });
		if (!dropFirst) await drop();
		expect(await group?.closed).toMatchObject({ code });
	} finally {
		track.close();
		subscriber.close();
	}
});

// Lite-07: a publisher resets a Group Stream after its header with no drop, since the header it still
// delivers accounts for the group. The subscription's end then waits on nothing, not even the grace.
// Mirrors the Rust `lite07_a_reset_after_the_header_delivers_it_and_names_nothing`.
test("lite-07: a group reset after its header settles the end without a drop", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 0n) }]);

		const reset = handStream(version);
		reset.write(await liteFrame(new Uint8Array([1])));
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), reset.reader);
		const group = await track.recvGroup();
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([1]));
		reset.reset(StreamCode.Old);
		await running;
		expect(await group?.closed).toMatchObject({ code: StreamCode.Old });

		let fin = false;
		void request.finished.then(() => {
			fin = true;
		});
		await respond(request, version, [{ end: new SubscribeEnd(1n) }]);
		await drainReactions();
		expect(fin).toBe(true);
		request.inbound.close();
		expect(await track.recvGroup()).toBeUndefined();
		expect(await track.closed).toBeNull();
	} finally {
		track.close();
		subscriber.close();
	}
});

// Lite-06: Chromium can lose the reset of a Group Stream, leaving it open after its data forever, and
// lite-06 names no drop to account for the group. Once the publisher ended the subscription and the
// grace passed with the stream delivering nothing, the group ends with an error a reader can fetch
// from, and the subscription ends; a stream still delivering within each grace is waited for.
test("lite-06: a group stream silent for the grace after the end is ended with an error", async () => {
	const clock = manual();
	const version = Version.DRAFT_06;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const consumer = subscriber.consume(Path.from("room")).track("video");
	const track = consumer.subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		const subscribe = await opened(1);
		await subscribe.reading;
		await respond(subscribe, version, [{ start: answer(version, 0n) }]);

		const lost = handStream(version);
		lost.write(
			await Writer.collect(version, async (w) => {
				await w.u62(0n);
				await w.u53(1);
				await w.write(new Uint8Array([1]));
			}),
		);
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), lost.reader);
		const group = await track.recvGroup();
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([1]));

		await respond(subscribe, version, [{ end: new SubscribeEnd(1n) }], true);
		await drainReactions();
		// Within the grace the stream may still deliver its end.
		await clock.advance(GRACE.div(2));
		expect(group?.closed.peek()).toBeUndefined();

		await clock.advance(GRACE);
		await running;
		const err = await group?.closed;
		expect(err).toMatchObject({ code: StreamCode.DeliveryTimeout });
		expect(await track.recvGroup()).toBeUndefined();

		// The reader that still wants the group asks upstream again, on the finished copy, and gets it whole.
		const fetch = consumer.fetchGroup(0n);
		const recovery = await opened(2);
		const sent = new Reader(recovery.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		const asked = await Subscribe.decode(sent, version);
		await respond(recovery, version, [{ start: answer(version, 0n) }]);
		const refetched = handStream(version);
		refetched.write(
			await Writer.collect(version, async (w) => {
				await w.u62(0n);
				await w.u53(1);
				await w.write(new Uint8Array([1]));
			}),
		);
		refetched.finish();
		await subscriber.runGroup(new Group({ subscribe: asked.id, key: 0n }), refetched.reader);
		expect((await (await fetch).readFrame())?.payload).toEqual(new Uint8Array([1]));
	} finally {
		track.close();
		subscriber.close();
	}
});

// Lite-05 specified an inclusive SUBSCRIBE_END, which @moq/net 0.1.3 to 0.1.9 sent, so a recovery there
// keeps owing its end group, which may still be in flight.
test("lite-05: a recovery keeps owing its inclusive end group", async () => {
	const version = Version.DRAFT_05;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const consumer = subscriber.consume(Path.from("room")).track("video");
	try {
		const fetch = consumer.fetchGroup(0n);
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		await opened(1);
		const recovery = await opened(2);
		const sent = new Reader(recovery.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		const asked = await Subscribe.decode(sent, version);
		await respond(recovery, version, [{ start: answer(version, 0n) }, { end: new SubscribeEnd(0n) }]);
		await drainReactions();
		const stream = handStream(version);
		stream.write(
			await Writer.collect(version, async (w) => {
				await w.u62(0n);
				await w.u53(1);
				await w.write(new Uint8Array([1]));
			}),
		);
		stream.finish();
		await subscriber.runGroup(new Group({ subscribe: asked.id, key: 0n }), stream.reader);
		expect((await (await fetch).readFrame())?.payload).toEqual(new Uint8Array([1]));
	} finally {
		subscriber.close();
	}
});

// Lite-06: a Group Stream still delivering past the subscription's end, each frame within the grace of
// the one before, is waited for and finishes whole.
test("lite-06: a group stream still delivering after the end finishes whole", async () => {
	const clock = manual();
	const version = Version.DRAFT_06;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 0n) }]);

		const slow = handStream(version);
		const frame = (delta: bigint, byte: number) =>
			Writer.collect(version, async (w) => {
				await w.u62(delta);
				await w.u53(1);
				await w.write(new Uint8Array([byte]));
			});
		slow.write(await frame(0n, 1));
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), slow.reader);
		const group = await track.recvGroup();
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([1]));

		await respond(request, version, [{ end: new SubscribeEnd(1n) }], true);
		await drainReactions();
		// Three grace periods in all, with a frame inside each.
		for (const byte of [2, 3, 4]) {
			await clock.advance(GRACE.mul(3).div(4));
			slow.write(await frame(0n, byte));
			expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([byte]));
			expect(group?.closed.peek()).toBeUndefined();
		}
		slow.finish();
		await running;
		expect(await group?.closed).toBeNull();
		expect(await track.recvGroup()).toBeUndefined();
	} finally {
		track.close();
		subscriber.close();
	}
});

// Firefox loses the reset code even after the header. Only the subscription can say why.
test.each(["before data", "after data", "after our FIN", "no verdict"] as const)(
	"a code-less reset waits for OLD (%s)",
	async (order) => {
		const version = Version.DRAFT_07;
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const track = subscriber
			.consume(Path.from("room"))
			.track("video")
			.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
		try {
			await opened(0);
			await answerTrackInfo(streams[0], version, 1000);
			const request = await opened(1);
			await request.reading;
			await respond(request, version, [{ start: answer(version, 0n) }]);

			const first = handStream(version);
			if (order !== "before data") first.write(await liteFrame(new Uint8Array([1])));
			const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), first.reader);
			const group = await track.recvGroup();
			if (order !== "before data") expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([1]));
			const lost = new TypeError("Error in input stream");
			const canShare = () => subscriber.canDeduplicateFetch(Path.from("room"), { id: 0 }, "video", 0n, false);
			expect(canShare()).toBe(true);
			first.error(lost);
			await running;
			expect(group?.closed.peek()).toBeUndefined();
			expect(canShare()).toBe(false);
			if (order === "no verdict") {
				await respond(request, version, [{ end: new SubscribeEnd(1n) }], true);
				await drainReactions();
				expect(group?.closed.peek()).toBe(lost);
			} else {
				if (order === "after our FIN") {
					await respond(request, version, [{ end: new SubscribeEnd(1n) }]);
					await request.finished;
					expect(group?.closed.peek()).toBeUndefined();
				}
				await respond(request, version, [{ old: new SubscribeOld({ start: 0n, end: 1n, maxAge: 1000 }) }]);
				await drainReactions();
				expect(group?.closed.peek()).toMatchObject({ code: StreamCode.Old });
			}
		} finally {
			track.close();
			subscriber.close();
		}
	},
);

// The upstream judged the copy at the live edge. A wider routed reader can recover
// the unread suffix only if the decoded stream's bare reset takes the OLD verdict.
test("a wider reader recovers a code-less reset after the GROUP header", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const source = subscriber.consume(Path.from("room"));
	const narrow = source.track("video").subscribe(withMax({ delay: { max: Duration.ZERO } }));
	const front = new Front();
	front.serve(source);
	try {
		await answerTrackInfo(await opened(0), version, 1000);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 0n) }]);
		const wide = front.consumer.track("video").subscribe({ ranges: [{}] });
		const sentLive = new Reader(request.outbound, undefined, version);
		expect(await sentLive.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sentLive, version);
		const update = await SubscribeUpdate.decode(sentLive, version);
		expect(update.ranges).toHaveLength(1);
		await respond(request, version, [{ start: answer(version, 0n, 1n) }]);
		const first = handStream(version);
		const header = new Group({ subscribe: 0n, key: 0n });
		first.write(await Writer.collect(version, (writer) => header.encode(writer, version)));
		const running = subscriber.runGroup(await Group.decode(first.reader, version), first.reader);
		first.write(await liteFrame(new Uint8Array([1])));
		const group = await wide.recvGroup();
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([1]));
		first.error(new TypeError("Error in input stream"));
		await running;
		const next = group?.readFrame();
		await respond(request, version, [{ old: new SubscribeOld({ start: 0n, end: 1n, maxAge: 0 }) }]);
		await drainReactions();
		expect(streams).toHaveLength(4);
		await answerTrackInfo(streams[2], version, 1000);
		const recovery = streams[3];
		const sent = new Reader(recovery.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		const ask = await Subscribe.decode(sent, version);
		expect(ask.ranges?.[0].start).toEqual({ absolute: 0n, frame: 1 });
		const rest = await deliver(subscriber, recovery, ask.id, 0n, 1);
		rest.write(new Uint8Array([2, 0, 2])); // Length plus one, timestamp delta, payload.
		rest.finish();
		recovery.inbound.close();
		await rest.running;
		expect((await next)?.payload).toEqual(new Uint8Array([2]));
		wide.close();
	} finally {
		narrow.close();
		front.consumer.close();
		source.close();
		subscriber.close();
	}
});

// The publisher resets group 1 whenever it serves it, each time while the reader is busy with a newer
// group, so nothing takes the copy before its reset. The reader asks again once and reads on, and a
// group reset once arrives by its recovery. Mirrors the Rust integration tests in `group_reset.rs`.
test.each([
	["plain", 1],
	["plain", Number.POSITIVE_INFINITY],
	["routed", 1],
	["routed", Number.POSITIVE_INFINITY],
] as const)(
	"lite-07: a group its publisher keeps resetting is recovered once (%s, %d resets)",
	async (kind, resets) => {
		const clock = manual();
		const version = Version.DRAFT_07;
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const source = subscriber.consume(Path.from("room"));
		const front = new Front();
		front.serve(source);
		const track = (kind === "routed" ? front.consumer : source).track("video").subscribe({ ranges: [{}] });
		let served = 0;
		const serve = async (subscribe: bigint, key: bigint) => {
			const stream = handStream(version);
			if (key === 1n && served++ < resets) stream.reset(StreamCode.TimestampMismatch);
			else {
				stream.write(await liteFrame(new Uint8Array([Number(key)])));
				stream.finish();
			}
			await subscriber.runGroup(new Group({ subscribe, key }), stream.reader);
		};
		const got: bigint[] = [];
		const read = async () => {
			const group = await track.recvGroup();
			if (group) got.push(group.start);
		};
		try {
			await answerTrackInfo(await opened(0), version, 1000);
			const live = await opened(1);
			await live.reading;
			await respond(live, version, [{ start: answer(version, 0n) }]);
			for (const key of [0n, 1n, 2n]) await serve(0n, key);
			await read();
			await read();

			// Rounds in which a repeated recovery would go out and be reset again.
			let seen = streams.length;
			const recoveries: FakeStream[] = [];
			for (let round = 0; round < 10; round++) {
				const reading = read();
				await drainReactions();
				await clock.advance(Duration.millis(100));
				await drainReactions();
				await serve(0n, BigInt(3 + round));
				await reading;
				for (; seen < streams.length; seen++) {
					const recovery = streams[seen];
					recoveries.push(recovery);
					const sent = new Reader(recovery.outbound, undefined, version);
					expect(await sent.u53()).toBe(StreamId.Subscribe);
					const ask = await Subscribe.decode(sent, version);
					await respond(recovery, version, [{ start: answer(version, 1n) }]);
					await serve(ask.id, 1n);
					recovery.inbound.close();
				}
			}
			expect(recoveries).toHaveLength(1);
			expect(served).toBe(2);
			expect(got.includes(1n)).toBe(resets === 1);
		} finally {
			track.close();
			front.consumer.close();
			source.close();
			subscriber.close();
		}
	},
);

// A Group Stream reset while it waits for its subscription's TRACK_INFO still opens and fails its
// group once the info lands, so the reader recovers it like any other reset. Mirrors the Rust
// integration tests in `group_reset.rs`.
test.each(["ordered", "unordered"] as const)(
	"lite-07: a group reset before TRACK_INFO is recovered (%s)",
	async (kind) => {
		const version = Version.DRAFT_07;
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const source = subscriber.consume(Path.from("room"));
		const track = source.track("video").subscribe({ ranges: [{}] });
		const ordered = kind === "ordered" ? track.ordered() : undefined;
		const got: bigint[] = [];
		const read = async () => {
			while (got.length < 3) {
				const group = await (ordered ? ordered.nextGroup() : track.recvGroup());
				if (!group) return;
				expect((await group.readFrame())?.payload).toEqual(new Uint8Array([Number(group.start)]));
				got.push(group.start);
			}
		};
		const serve = async (subscribe: bigint, key: bigint, reset: boolean) => {
			const stream = handStream(version);
			if (reset) stream.reset(StreamCode.Internal);
			else {
				stream.write(await liteFrame(new Uint8Array([Number(key)])));
				stream.finish();
			}
			return { running: subscriber.runGroup(new Group({ subscribe, key }), stream.reader) };
		};
		try {
			const info = await opened(0);
			const live = await opened(1);
			await live.writing;
			const parked = [await serve(0n, 0n, false), await serve(0n, 1n, true), await serve(0n, 2n, false)];
			const reading = read();
			await drainReactions();
			expect(got).toEqual([]);

			await answerTrackInfo(info, version, 1000);
			await respond(live, version, [
				{ start: answer(version, 0n, 0n, { position: { group: 2n, frame: 1 }, ended: true }) },
			]);
			await Promise.all(parked.map(({ running }) => running));

			const recovery = await opened(2);
			const sent = new Reader(recovery.outbound, undefined, version);
			expect(await sent.u53()).toBe(StreamId.Subscribe);
			const ask = await Subscribe.decode(sent, version);
			expect(ask.ranges?.[0].start?.absolute).toBe(1n);
			await respond(recovery, version, [{ start: answer(version, 1n) }]);
			await (await serve(ask.id, 1n, false)).running;
			recovery.inbound.close();

			await reading;
			if (kind === "unordered") got.sort();
			expect(got).toEqual([0n, 1n, 2n]);
			expect(streams).toHaveLength(3);
		} finally {
			track.close();
			source.close();
			subscriber.close();
		}
	},
);

// Lite-07: a fetch's Group Stream reset to make room competes for the same cap. When Firefox drops
// the reset's code, the drop the publisher names the group in ends it as not found here, before or
// after the reset lands; when Chromium loses the reset itself, the drop ends the stream, even one
// whose header the drop overtook.
test.each(["before", "after", "without", "overtaking", "skip"] as const)(
	"a fetch whose reset lost its code ends with the control verdict (%s)",
	async (order) => {
		const version = Version.DRAFT_07;
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const fetch = subscriber.fetchGroup(Path.from("room"), "video", 0n);
		try {
			await opened(0);
			await answerTrackInfo(streams[0], version, 1000);
			const request = await opened(1);
			await request.reading;
			await respond(request, version, [{ start: answer(version, 0n) }]);

			const range = { start: 0n, end: 1n };
			const drop = order === "skip" ? { skip: new SubscribeSkip(range) } : { drop: new SubscribeDrop(range) };
			if (order === "overtaking") {
				await respond(request, version, [drop]);
				await drainReactions();
				const late = handStream(version);
				late.write(await liteFrame(new Uint8Array([1])));
				await subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), late.reader);
				request.inbound.close();
				await expect(fetch).rejects.toMatchObject({ code: StreamCode.NotFound });
				return;
			}
			const stream = handStream(version);
			stream.write(await liteFrame(new Uint8Array([1])));
			const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), stream.reader);
			const group = await fetch;
			expect((await group.readFrame())?.payload).toEqual(new Uint8Array([1]));

			if (order !== "after") await respond(request, version, [drop]);
			if (order !== "without" && order !== "skip") {
				stream.error(new TypeError("Error in input stream"));
				await running;
			}
			if (order === "after") await respond(request, version, [drop]);
			request.inbound.close();
			expect(await group.closed).toMatchObject({
				code: order === "skip" ? StreamCode.Skip : StreamCode.NotFound,
			});
			await running;
		} finally {
			subscriber.close();
		}
	},
);

// Lite-07: Chromium can lose the reset of a Group Stream it has not handed to the page yet, which
// leaves the stream open forever. The publisher names every group whose stream it resets without a
// reliable reset in a drop, which accounts for the group, so the stream holds the subscription's end
// no longer, before or after its header. The drop also stops the stream before SUBSCRIBE_END.
test.each([
	["stale", "before"],
	["stale", "after"],
	["final", "before"],
	["final", "after"],
] as const)("a drop lets go of a stream whose reset was lost (%s drop %s its header)", async (kind, order) => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 0n) }]);

		const drop: SubscribeResponse =
			kind === "stale"
				? { old: new SubscribeOld({ start: 0n, end: 1n, maxAge: 1000 }) }
				: { drop: new SubscribeDrop({ start: 0n, end: 1n }) };
		if (order === "before") {
			await respond(request, version, [drop]);
			await drainReactions();
		}
		const lost = handStream(version);
		lost.write(await liteFrame(new Uint8Array([1])));
		let ended = false;
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), lost.reader).then(() => {
			ended = true;
		});
		let group: GroupConsumer | undefined;
		if (order === "after") {
			group = await track.recvGroup();
			expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([1]));
			await respond(request, version, [drop]);
		}
		await drainReactions();
		const code = kind === "stale" ? StreamCode.Old : StreamCode.Cancel;
		expect(lost.stopped()).toMatchObject({ code });
		expect(ended).toBe(true);
		if (order === "after") expect(group?.closed.peek()).toMatchObject({ code });
		else expect(hooks.holdsGroup(track, 0n)).toBe(false);

		let fin = false;
		void request.finished.then(() => {
			fin = true;
		});
		await respond(request, version, [{ end: new SubscribeEnd(1n) }]);
		await drainReactions();
		expect(fin).toBe(true);

		request.inbound.close();
		await running;
	} finally {
		track.close();
		subscriber.close();
	}
});

// Lite-07: a Group Stream can wait unread on a copy of its group still arriving, as a recovery's does
// on the copy its subscription shares. A drop that lands during that wait lets go of the stream,
// whose reset the browser may lose, so the subscription's end waits out no timer.
test("a drop during a duplicate wait lets go of a stream whose reset was lost", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 0n) }]);

		// The copy still arriving, then a stream of the same group that waits on it.
		const first = handStream(version);
		first.write(await liteFrame(new Uint8Array([1])));
		void subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), first.reader);
		const group = await track.recvGroup();
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([1]));
		const lost = handStream(version);
		lost.write(await liteFrame(new Uint8Array([1])));
		let ended = false;
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), lost.reader).then(() => {
			ended = true;
		});
		await drainReactions();

		let fin = false;
		void request.finished.then(() => {
			fin = true;
		});
		await respond(request, version, [
			{ drop: new SubscribeDrop({ start: 0n, end: 1n }) },
			{ end: new SubscribeEnd(1n) },
		]);
		await drainReactions();
		expect(fin).toBe(true);
		request.inbound.close();
		await drainReactions();
		expect(ended).toBe(true);
		await running;
	} finally {
		track.close();
		subscriber.close();
	}
});

// Lite-07: a Group Stream waiting unread on a copy of its group that another stream delivers, such
// as a recovery's, does not hold the end: that copy's stream holds the end of whatever carries it,
// so a stall there never pins this subscription's. Once that copy fails, this stream takes the group
// and holds the end while it reads.
test("a duplicate wait does not hold the end", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	type Entry = { track: Producer; tail: { reading: boolean } };
	let entry: Entry | undefined;
	const internal = subscriber as unknown as {
		runResponses: (stream: unknown, entry: Entry) => Promise<void>;
	};
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((stream, captured) => {
		entry = captured;
		return runResponses(stream, captured);
	});
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 0n) }]);
		if (!entry) throw new Error("no subscription");

		// A copy of group 0 this subscription's tail does not count, still arriving.
		const other = hooks.receiveGroup(entry.track, { start: 0n, offset: 0 });
		// A reset can arrive while the first copy is still live and the duplicate holds
		// unread reliable bytes. Its reader must cancel without pulling those bytes.
		const reset = new AbortController();
		let cancelled = false;
		const parked = Object.assign(
			new ReadableStream<Uint8Array>(
				{
					pull() {
						throw new Error("parked duplicate read its prefix");
					},
					cancel() {
						cancelled = true;
					},
				},
				{ highWaterMark: 0 },
			),
			{ resetSignal: reset.signal },
		);
		const parkedGroup = subscriber.runGroup(
			new Group({ subscribe: 0n, key: 0n }),
			new Reader(parked, undefined, version),
		);
		await drainReactions();
		expect(cancelled).toBe(false);
		reset.abort(toTransport(StreamCode.Cancel, "peer reset"));
		await parkedGroup;
		expect(cancelled).toBe(true);

		const duplicate = handStream(version);
		duplicate.write(await liteFrame(new Uint8Array([1])));
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), duplicate.reader);
		await drainReactions();
		expect(entry.tail.reading).toBe(false);

		hooks.abortGroup(other, new StreamError(StreamCode.Cancel));
		await drainReactions();
		expect(entry.tail.reading).toBe(true);
		duplicate.finish();
		await running;
		expect(entry.tail.reading).toBe(false);
	} finally {
		responses.mockRestore();
		track.close();
		subscriber.close();
	}
});

// Lite-07: a header that arrives after the grace gave up on its gap is covered by the tail, but
// no drop accounts for it, so its stream is still delivering and holds the end until it is read.
test("a stream whose gap the grace gave up on still holds the end", async () => {
	const clock = manual();
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 0n) }]);
		// Group 2 opens a gap at 1, which the grace gives up on by the time group 3 arrives.
		for (const key of [0n, 2n, 3n]) {
			const stream = handStream(version);
			stream.finish();
			await subscriber.runGroup(new Group({ subscribe: 0n, key: key }), stream.reader);
			await clock.advance(GRACE.mul(2));
		}

		const late = handStream(version);
		late.write(await liteFrame(new Uint8Array([1])));
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 1n }), late.reader);
		await drainReactions();
		await respond(request, version, [{ end: new SubscribeEnd(4n) }]);
		await drainReactions();

		let fin = false;
		void request.finished.then(() => {
			fin = true;
		});
		await clock.advance(GRACE.mul(3));
		expect(fin).toBe(false);
		late.finish();
		await running;
		await drainReactions();
		expect(fin).toBe(true);
	} finally {
		track.close();
		subscriber.close();
	}
});

// Lite-07: a malformed FRAME on a Group Stream, such as bytes after GROUP_END, ends only that stream
// and its group, never the session. Mirrors the Rust `UniState::Group`.
test("a malformed lite-07 group stream ends only its group", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe({ ranges: [{}] });
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		await (await opened(1)).reading;

		// A reserved Group Start fails before opening a group. The next stream still delivers.
		const reserved = new Group({ subscribe: 0n, key: RESERVED });
		await expect(subscriber.runGroup(reserved, await groupStream(0))).rejects.toMatchObject({
			code: StreamCode.MalformedTrack,
		});

		const zero = new TextEncoder().encode("zero");
		const first = handStream(version);
		first.write(await liteFrame(zero));
		// A zero Payload Length, the End, then a byte where only the FIN may follow.
		first.write(
			await Writer.collect(version, async (w) => {
				await w.u53(0);
				await w.u62(1000n);
				await w.u53(0);
			}),
		);
		first.finish();
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 3n }), first.reader);
		const group = await track.recvGroup();
		expect((await group?.readFrame())?.payload).toEqual(zero);

		// The stream ends without the session: nothing escapes for the connection to close it with.
		await expect(running).resolves.toBeUndefined();
		expect(await group?.closed).toMatchObject({ code: StreamCode.MalformedTrack });
	} finally {
		track.close();
		subscriber.close();
	}
});

// Lite-07: a GROUP_END accounts for the starts inside the group's span, `(start, End)`, in the
// subscription's tail as the group itself is, and the copy records them skipped, ending at End.
test("a lite-07 GROUP_END accounts for the starts inside its group's span", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	type Entry = { tail: { covers(start: bigint, end: bigint): boolean } };
	let entry: Entry | undefined;
	const internal = subscriber as unknown as {
		runResponses: (stream: unknown, entry: Entry) => Promise<void>;
	};
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((stream, captured) => {
		entry = captured;
		return runResponses(stream, captured);
	});
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe({ ranges: [{}] });
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		await (await opened(1)).reading;

		const stream = handStream(version);
		// Frame 0 at the group's start, then the End 500 past it.
		stream.write(await liteFrame(new Uint8Array([1])));
		stream.write(
			await Writer.collect(version, async (w) => {
				await w.u53(0);
				await w.u62(500n);
			}),
		);
		stream.finish();
		await subscriber.runGroup(new Group({ subscribe: 0n, key: 1000n }), stream.reader);
		const group = await track.recvGroup();
		expect((await group?.readFrame())?.timestamp?.value).toBe(1000);
		expect(group?.end).toBe(1500n);
		if (!entry) throw new Error("no subscription");
		expect(entry.tail.covers(1000n, 1500n)).toBe(true);
		expect(entry.tail.covers(1500n, 1501n)).toBe(false);
		expect(hooks.holeEnd(track, 1200n, false)).toBe(1500n);
	} finally {
		responses.mockRestore();
		track.close();
		subscriber.close();
	}
});

// Lite-07: a GROUP_END past the next group's start would hold that start inside the group's span,
// so it fails only its group with TimestampMismatch; an end at that start is adjacent, and taken.
// Mirrors the Rust `a_group_end_past_the_next_start_is_refused`.
test.each([
	[1001n, false],
	[1000n, true],
])("a lite-07 GROUP_END %p past its start fails its group unless the next starts there", async (end, taken) => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe({ ranges: [{}] });
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		await (await opened(1)).reading;

		const higher = handStream(version);
		higher.write(await liteFrame(new Uint8Array([1])));
		higher.finish();
		await subscriber.runGroup(new Group({ subscribe: 0n, key: 2000n }), higher.reader);
		expect((await track.recvGroup())?.start).toBe(2000n);

		// Take the lower group before its invalid end would withhold it.
		const stream = handStream(version);
		stream.write(await liteFrame(new Uint8Array([1])));
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 1000n }), stream.reader);
		const lower = await track.recvGroup();
		expect((await lower?.readFrame())?.timestamp?.value).toBe(1000);
		stream.write(
			await Writer.collect(version, async (w) => {
				await w.u53(0);
				await w.u62(end);
			}),
		);
		stream.finish();
		await running;
		if (taken) expect(lower?.end).toBe(2000n);
		else expect(await lower?.closed).toBeInstanceOf(TimestampMismatch);
	} finally {
		track.close();
		subscriber.close();
	}
});

// A TRACK reset while its SUBSCRIBE is live fails the subscription, so the origin can try another
// route, and resets the SUBSCRIBE.
test("a reset track rejects the subscription and resets its subscribe", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	try {
		await opened(0);
		await (await opened(1)).writing;
		streams[0].inbound.error(new Error("peer reset"));
		expect(await track.closed).toBeInstanceOf(Error);
		await streams[1].aborted;
	} finally {
		track.close();
		subscriber.close();
		warn.mockRestore();
	}
});

test("a fetch started after the subscriber closes rejects without opening a stream", async () => {
	const { quic, streams } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	subscriber.close();

	const err = await subscriber.fetchGroup(Path.from("room"), "video", 0n).catch((err: unknown) => err);
	expectCut(err, undefined);
	expect(streams.length).toBe(0);
});

// The grant watch is armed before the first check, so a shrink while TRACK_INFO is still in
// flight refuses the subscription and resets the SUBSCRIBE sent beside its TRACK.
test("a grant that shrinks while the subscription sets up refuses it", async () => {
	const { quic, streams, opened } = fakeSession();
	const scoped = (prefix: string): Grant => ({
		publish: new Path.Prefixes(),
		subscribe: new Path.Prefixes([Path.Prefix.parse(prefix)]),
	});
	const grant = new Signal<Grant | undefined>(scoped("room"));
	const subscriber = new Subscriber(quic, Version.DRAFT_05, toHop(1n), undefined, undefined, undefined, grant);

	const track = subscriber.consume(Path.from("room/cam")).track("video").subscribe().ordered();
	const next = track.nextGroup().catch((err: unknown) => err);

	// Parked on TRACK_INFO when the grant shrinks, which ends the TRACK exchange too.
	await opened(0);
	await streams[0].reading;
	grant.set(scoped("other"));

	const err = await next;
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.Unauthorized);
	await streams[1].aborted;
	expect(streams.length).toBe(2);

	track.close();
});

test("an already-aborted fetch rejects without opening a stream", async () => {
	const { quic, streams } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const cause = new Error("gone");

	const err = await subscriber
		.fetchGroup(Path.from("room"), "video", 0n, { signal: AbortSignal.abort(cause) })
		.catch((err: unknown) => err);
	expect(err).toBe(cause);
	expect(streams.length).toBe(0);
});

// A fetch's SUBSCRIBE goes out alongside the TRACK stream, not a round trip after it, and its
// group is read only once TRACK_INFO says the timescale.
test("a fetch's SUBSCRIBE goes out before TRACK_INFO answers", async () => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));

	let fetched: GroupConsumer | undefined;
	const fetch = subscriber.fetchGroup(Path.from("room"), "video", 0n).then((group) => {
		fetched = group;
		return group;
	});
	await opened(0);
	await opened(1);
	await streams[1].finished;

	// The group arrives, but nothing is handed out before the info.
	const group = await deliver(subscriber, streams[1]);
	await group.frame(new Uint8Array([1]));
	group.finish();
	for (let i = 0; i < 64; i++) await Promise.resolve();
	expect(fetched).toBeUndefined();

	await answerTrackInfo(streams[0], Version.DRAFT_07);
	expect((await (await fetch).readFrame())?.payload).toEqual(new Uint8Array([1]));

	subscriber.close();
});

test.each([undefined, 1n])("a fetch honors OLD after START at %p", async (start) => {
	const version = Version.DRAFT_07;
	const { quic, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	try {
		const fetch = subscriber.fetchGroup(Path.from("room"), "video", 0n);
		await answerTrackInfo(await opened(0), version);
		const request = await opened(1);
		await respond(request, version, [{ start: answer(version, start) }]);
		await respond(request, version, [{ old: new SubscribeOld({ start: 0n, end: 1n, maxAge: 1000 }) }], true);
		await expect(fetch).rejects.toMatchObject({ code: StreamCode.Old });
	} finally {
		subscriber.close();
	}
});

test("a failed TRACK_INFO fails the SUBSCRIBE sent alongside it", async () => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));

	const fetch = subscriber.fetchGroup(Path.from("room"), "video", 0n).catch((err: unknown) => err);
	await opened(0);
	await opened(1);
	await streams[1].finished;

	streams[0].inbound.error(new StreamError(StreamCode.NotFound, { message: "no such track" }));
	expect(await fetch).toBeInstanceOf(Error);
	await streams[1].cancelled;

	subscriber.close();
});

test("a recovery requests its suffix separately from a concurrent whole-group fetch", async () => {
	const version = Version.DRAFT_07;
	const { quic, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	try {
		const path = Path.from("room");
		const suffix = subscriber.fetchGroup(path, "video", 3n, { frameStart: 2, priority: 7 });
		await answerTrackInfo(await opened(0), version);
		const stream = await opened(1);
		await stream.finished;
		const sent = new Reader(stream.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		const request = await Subscribe.decode(sent, version);
		expect(request.ranges).toMatchObject([
			{ start: { absolute: 3n, frame: 2 }, end: { absolute: 4n, frame: 0 }, priority: 7 },
		]);
		const whole = subscriber.fetchGroup(path, "video", 3n);
		await answerTrackInfo(await opened(2), version);
		const other = await opened(3);
		const rest = await deliver(subscriber, stream, 0n, 3n, 2);
		await rest.frame(Uint8Array.of(2));
		rest.finish();
		const all = await deliver(subscriber, other, 1n, 3n);
		for (const frame of [0, 1, 2]) await all.frame(Uint8Array.of(frame));
		all.finish();
		expect((await (await suffix).readFrame())?.payload).toEqual(Uint8Array.of(2));
		expect((await (await whole).readFrame())?.payload).toEqual(Uint8Array.of(0));
	} finally {
		subscriber.close();
	}
});

// Coalesced fetches share one SUBSCRIBE. An abort releases only that caller's share; the stream is
// cancelled once the last sharer leaves, before its SUBSCRIBE is sent if it can be.
test("one of two fetch sharers aborting leaves the other's fetch", async () => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));

	const controller = new AbortController();
	const a = subscriber.fetchGroup(Path.from("room"), "video", 0n, { signal: controller.signal });
	const b = subscriber.fetchGroup(Path.from("room"), "video", 0n);

	await opened(0);
	await answerTrackInfo(streams[0], Version.DRAFT_07);
	await opened(1);
	await streams[1].reading;

	const cause = new Error("gone");
	controller.abort(cause);
	expect(await a.catch((err: unknown) => err)).toBe(cause);

	let aborted = false;
	void streams[1].aborted.then(() => {
		aborted = true;
	});
	const delivered = await deliver(subscriber, streams[1]);
	await delivered.frame(new Uint8Array([1]));
	delivered.finish();
	const group = await b;
	expect((await group.readFrame())?.payload).toEqual(new Uint8Array([1]));
	expect(aborted).toBe(false);

	subscriber.close();
});

test.each([
	["the TRACK_INFO", "track"],
	["the SUBSCRIBE", "fetch"],
] as const)("the last fetch sharer aborting during %s cancels it", async (_, stage) => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));

	const first = new AbortController();
	const second = new AbortController();
	const a = subscriber.fetchGroup(Path.from("room"), "video", 0n, { signal: first.signal });
	const b = subscriber.fetchGroup(Path.from("room"), "video", 0n, { signal: second.signal });

	await opened(0);
	await streams[0].reading;
	if (stage === "fetch") {
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		await opened(1);
		await streams[1].reading;
	}

	first.abort(new Error("first"));
	second.abort(new Error("second"));
	expect(((await a.catch((err: unknown) => err)) as Error).message).toBe("first");
	expect(((await b.catch((err: unknown) => err)) as Error).message).toBe("second");

	if (stage === "track") {
		// The abandoned TRACK exchange is reset promptly, with the SUBSCRIBE sent alongside it.
		expect((fromTransport(await streams[0].aborted) as StreamError).code).toBe(StreamCode.Cancel);
		expect((fromTransport(await streams[1].cancelled) as StreamError).code).toBe(StreamCode.Cancel);
		expect(streams.length).toBe(2);
	} else {
		expect((fromTransport(await streams[1].cancelled) as StreamError).code).toBe(StreamCode.Cancel);
	}

	subscriber.close();
});

// The fetch is withdrawn the moment it is cancelled, so a fetch arriving at any point after the
// last sharer left either revives it or starts a fresh one, never joins the cancelled one.
test("a fetch after the last sharer left is never failed with the cancelled one", async () => {
	for (let depth = 0; depth < 32; depth++) {
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));

		const controller = new AbortController();
		const a = subscriber.fetchGroup(Path.from("room"), "video", 0n, { signal: controller.signal });
		void a.catch(() => undefined);
		await opened(0);
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		await opened(1);
		await streams[1].reading;

		controller.abort(new Error("gone"));
		for (let i = 0; i < depth; i++) await Promise.resolve();
		const b = subscriber.fetchGroup(Path.from("room"), "video", 0n).catch((err: unknown) => err);
		for (let i = 0; i < 64; i++) await Promise.resolve();

		// The group answers whichever SUBSCRIBE the late caller is waiting on.
		if (streams.length > 2) {
			await answerTrackInfo(streams[2], Version.DRAFT_07);
			await opened(3);
			await streams[3].reading;
			const delivered = await deliver(subscriber, streams[3], 1n);
			await delivered.frame(new Uint8Array([1]));
			delivered.finish();
		} else {
			// Only open if the late caller revived it.
			try {
				const delivered = await deliver(subscriber, streams[1]);
				await delivered.frame(new Uint8Array([1]));
				delivered.finish();
			} catch {}
		}
		const res = await b;
		expect(res instanceof Error ? `depth ${depth}: ${res.message}` : undefined).toBeUndefined();

		subscriber.close();
	}
});

// A fetch belongs to the consume that opened it. Once that consume is gone (a replaced
// identity's is evicted), a fresh one for the path opens its own SUBSCRIBE rather than reading the
// old one's, even while the old one is still open.
test("a fresh consume never joins a fetch an earlier one opened", async () => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const room = Path.from("room");

	const old = subscriber.consume(room);
	const fetch = old.track("video").fetchGroup(0n);
	await opened(0);
	await answerTrackInfo(streams[0], Version.DRAFT_07);
	await opened(1);
	await streams[1].reading;
	await (await deliver(subscriber, streams[1])).frame(new TextEncoder().encode("head"));
	const group = await fetch;
	old.close();

	const fresh = subscriber.consume(room);
	expect(fresh.closed).not.toBe(old.closed);
	void fresh
		.track("video")
		.fetchGroup(0n)
		.catch(() => {});
	await opened(2);

	group.close();
	fresh.close();
	subscriber.close();
});

// A reader leaving partway through a fetched group cancels its Group Stream: the truncated group
// must not end clean, as a FIN would make it read whole.
test("the last reader leaving mid-response cancels the fetch", async () => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));

	const fetch = subscriber.fetchGroup(Path.from("room"), "video", 0n);
	await opened(0);
	await answerTrackInfo(streams[0], Version.DRAFT_07);
	await opened(1);
	await streams[1].reading;

	const delivered = await deliver(subscriber, streams[1]);
	await delivered.frame(new TextEncoder().encode("head"));
	const group = await fetch;
	expect(new TextDecoder().decode((await group.readFrame())?.payload)).toBe("head");
	group.close();

	expect(((await delivered.stopped) as StreamError).code).toBe(StreamCode.Cancel);

	subscriber.close();
});

test.each(["initial", "track", "fetch", "body"] as const)(
	"a revoked grant refuses a fetch during %s",
	async (stage) => {
		const { quic, streams, opened } = fakeSession();
		const scoped = (prefix: string): Grant => ({
			publish: new Path.Prefixes(),
			subscribe: new Path.Prefixes([Path.Prefix.parse(prefix)]),
		});
		const grant = new Signal<Grant | undefined>(scoped(stage === "initial" ? "other" : "room"));
		const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n), undefined, undefined, undefined, grant);
		let result: unknown;
		let delivered: Awaited<ReturnType<typeof deliver>> | undefined;
		const pending = subscriber.fetchGroup(Path.from("room/cam"), "video", 0n).then(
			(group) => {
				result = group;
				return group;
			},
			(err: unknown) => {
				result = err;
				return err;
			},
		);
		try {
			if (stage !== "initial") {
				await opened(0);
				await streams[0].reading;
				if (stage !== "track") {
					await answerTrackInfo(streams[0], Version.DRAFT_07);
					await opened(1);
					await streams[1].reading;
				}
				if (stage === "body") {
					delivered = await deliver(subscriber, streams[1]);
					await delivered.frame(new TextEncoder().encode("head"));
					await pending;
				}
				grant.set(scoped("other"));
			}
			if (stage === "body") {
				const group = result as Awaited<ReturnType<Subscriber["fetchGroup"]>>;
				await group.closed;
				expect(group.closed.peek()).toBeInstanceOf(StreamError);
				expect((group.closed.peek() as StreamError).code).toBe(StreamCode.Unauthorized);
				if (!delivered) throw new Error("no group stream");
				expect(((await delivered.stopped) as StreamError).code).toBe(StreamCode.Unauthorized);
				group.close();
			} else {
				await pending;
				expect(result).toBeInstanceOf(StreamError);
				expect((result as StreamError).code).toBe(StreamCode.Unauthorized);
				if (stage === "initial") expect(streams).toHaveLength(0);
			}
		} finally {
			subscriber.close();
			await pending;
		}
	},
);

// Serve announcements and metadata on separate mock streams, with no wall-clock wait.
test.each([Version.DRAFT_05, Version.DRAFT_06])(
	"a retired handle on a wire without identities refuses new metadata on %s",
	async (version) => {
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const announced = subscriber.wireRoutes();
		await opened(0);
		const send = async (encode: (writer: Writer) => Promise<void>) => {
			const writer = new Writer(
				new WritableStream<Uint8Array>({
					write: (chunk) => streams[0].inbound.enqueue(new Uint8Array(chunk)),
				}),
				version,
			);
			await encode(writer);
		};
		const path = Path.from("pool");
		await send((writer) => new AnnounceOk(PEER, 0).encode(writer, version));
		await send((writer) =>
			encodeAnnounceBroadcast(writer, { status: "active", suffix: path, hops: [PUBLISHER_A] }, version),
		);
		await announced.next();
		const held = subscriber.consume(Path.from("pool/job"));
		const track = held.track("video");
		await send((writer) =>
			encodeAnnounceBroadcast(
				writer,
				version === Version.DRAFT_05 ? { status: "ended", suffix: path } : { status: "endedId", id: 0n },
				version,
			),
		);
		await announced.next();
		await send((writer) =>
			encodeAnnounceBroadcast(writer, { status: "active", suffix: path, hops: [PUBLISHER_B] }, version),
		);
		await announced.next();
		const result = track.info().catch((err: unknown) => err);
		await Promise.race([result, opened(1)]);
		// The unfixed implementation asks B and accepts its metadata.
		if (streams.length === 2) await answerTrackInfo(streams[1], version);
		expect(await result).toBeInstanceOf(Error);
		expect(streams.length).toBe(1);
		expect(held.closed.peek()).toBeUndefined();
		held.close();
		announced.close();
		subscriber.close();
	},
);

/** The identity an announcement names on a wire that carries one, `name` on lite-07. */
function named(version: Version, name: string): Identity.Valid | undefined {
	return version === Version.DRAFT_07 ? Identity.parse(name) : undefined;
}

// Announce PUBLISHER_A's `pool` on stream 0, under identity `a` where the wire carries one, and
// return how to withdraw it and how to announce PUBLISHER_B's, under `b`, in its place.
async function unpinnedPool(version: Version, streams: FakeStream[], announced: { next(): Promise<unknown> }) {
	const send = async (encode: (writer: Writer) => Promise<void>) => {
		const writer = new Writer(
			new WritableStream<Uint8Array>({
				write: (chunk) => streams[0].inbound.enqueue(new Uint8Array(chunk)),
			}),
			version,
		);
		await encode(writer);
	};
	const path = Path.from("pool");
	await send((writer) => new AnnounceOk(PEER, 0).encode(writer, version));
	await send((writer) =>
		encodeAnnounceBroadcast(writer, { status: "active", suffix: path, hops: [PUBLISHER_A] }, version),
	);
	await announced.next();
	const withdraw = async () => {
		await send((writer) =>
			encodeAnnounceBroadcast(
				writer,
				version === Version.DRAFT_05 ? { status: "ended", suffix: path } : { status: "endedId", id: 0n },
				version,
			),
		);
		await announced.next();
	};
	const announce = async () => {
		await send((writer) =>
			encodeAnnounceBroadcast(writer, { status: "active", suffix: path, hops: [PUBLISHER_B] }, version),
		);
		await announced.next();
	};
	return { withdraw, replace: () => withdraw().then(announce) };
}

// Write the subscribe responses to the subscriber, FINishing the stream when asked.
async function respond(stream: FakeStream, version: Version, responses: SubscribeResponse[], fin = false) {
	const chunks: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
		version,
	);
	for (const response of responses) await encodeSubscribeResponse(writer, response, version);
	for (const chunk of chunks) stream.inbound.enqueue(chunk);
	if (fin) stream.inbound.close();
}

// A SUBSCRIBE without an identity resolves whichever identity won the path when it arrived, so one
// unanswered when another identity takes the path is refused, a withdrawal followed by a new
// announcement included. One answered first stays on its identity, and a withdrawal alone leaves
// it to its answer, so a track that finished as its broadcast ended still arrives.
test.each([
	["unanswered on lite-05 is refused", Version.DRAFT_05, "replaced"],
	["unanswered on lite-06 is refused", Version.DRAFT_06, "replaced"],
	["answered on lite-06 stays", Version.DRAFT_06, "answered"],
	["unanswered on lite-05 finishes", Version.DRAFT_05, "withdrawn"],
	["unanswered on lite-06 finishes", Version.DRAFT_06, "withdrawn"],
] as const)("an unpinned SUBSCRIBE %s at a replacement or withdrawal", async (_, version, outcome) => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const announced = subscriber.wireRoutes();
	try {
		await opened(0);
		const pool = await unpinnedPool(version, streams, announced);
		const held = subscriber.consume(Path.from("pool/job"));
		const track = held.track("video").subscribe();
		await answerTrackInfo(await opened(1), version);
		const subscribe = await opened(2);
		await subscribe.reading;

		if (outcome === "answered") {
			await respond(subscribe, version, [{ start: answer(version, 0n) }]);
			await drainReactions();
			await pool.replace();
			await drainReactions();
			expect(track.closed.peek()).toBeUndefined();
		} else if (outcome === "withdrawn") {
			await pool.withdraw();
			await drainReactions();
			expect(track.closed.peek()).toBeUndefined();
			await respond(subscribe, version, [{ start: answer(version, 0n) }, { end: new SubscribeEnd(0n) }], true);
			expect(await track.closed).toBeNull();
		} else {
			await pool.replace();
			const err = await track.closed;
			expect(err).toBeInstanceOf(StreamError);
			expect((err as StreamError).code).toBe(StreamCode.Unroutable);
			await subscribe.aborted;
		}
		track.close();
		held.close();
	} finally {
		announced.close();
		subscriber.close();
		warn.mockRestore();
	}
});

// A TRACK answered while its SUBSCRIBE still waits for a stream belongs to the subscription, so
// a withdrawal then closes it rather than leaving it to a create that may never open. Only a
// minted identity ends with its route: a named one leaves the request to the peer.
test("a withdrawal while the subscribe opens closes the answered track", async () => {
	const version = Version.DRAFT_06;
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const { quic, streams, opened } = fakeSession([2]);
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const announced = subscriber.wireRoutes();
	try {
		await opened(0);
		const pool = await unpinnedPool(version, streams, announced);
		const held = subscriber.consume(Path.from("pool/job"));
		const track = held.track("video").subscribe();
		const info = await opened(1);
		await opened(2);
		await info.reading;
		await answerTrackInfo(info, version);
		await drainReactions();

		let finished = false;
		void info.finished.then(() => {
			finished = true;
		});
		await pool.withdraw();
		expect(await track.closed).toBeInstanceOf(Error);
		await drainReactions();
		expect(finished).toBe(true);
		track.close();
		held.close();
	} finally {
		announced.close();
		subscriber.close();
		warn.mockRestore();
	}
});

test("a listing whose readers leave as its token settles never reaches the wire", async () => {
	const { quic, streams } = fakeSession();
	let release!: () => void;
	const released = new Promise<void>((resolve) => (release = resolve));
	let ask!: () => void;
	const asked = new Promise<void>((resolve) => (ask = resolve));
	// Ignores `until`, so the wait settles admitted after the readers left.
	const auth = {
		ready: () => {
			ask();
			return released.then(() => true);
		},
	} as unknown as AuthSession;
	const subscriber = new Subscriber(
		quic,
		Version.DRAFT_07,
		toHop(1n),
		undefined,
		undefined,
		undefined,
		undefined,
		undefined,
		auth,
	);
	const held = subscriber.consume(Path.from("room"));
	const tracks = held.tracks();
	await asked;
	release();
	tracks.close();
	await yieldNow();
	expect(streams.length).toBe(0);
	held.close();
	subscriber.close();
});

test.each(["track", "fetch", "open"] as const)(
	"retirement settles coalesced fetches during %s setup",
	async (stage) => {
		const { quic, streams, opened } = fakeSession(stage === "open" ? [1] : []);
		const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
		const retired = new AbortController();
		const consumed = { id: 1, valid: retired.signal };
		const path = Path.from("room");
		const first = subscriber.fetchGroup(path, "video", 0n, {}, consumed).catch((err: unknown) => err);
		const second = subscriber.fetchGroup(path, "video", 0n, {}, consumed).catch((err: unknown) => err);
		await opened(0);
		if (stage !== "track") {
			await answerTrackInfo(streams[0], Version.DRAFT_07);
			await opened(1);
		}
		const cause = new Error("broadcast identity retired");
		retired.abort(cause);
		expect(await first).toBe(cause);
		expect(await second).toBe(cause);
		if (stage === "open") {
			// The SUBSCRIBE open left the line: the next open takes its stream rather than resetting it.
			streams[1].release();
			await drainReactions();
			const next = subscriber.fetchGroup(path, "video", 1n).catch((err: unknown) => err);
			await streams[1].writing;
			subscriber.close();
			await next;
			return;
		}
		const active = streams[stage === "track" ? 0 : 1];
		expect(await active.aborted).toBeDefined();
		subscriber.close();
	},
);

test("retirement preserves an accepted fetch and its coalesced reads", async () => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const retired = new AbortController();
	const consumed = { id: 1, valid: retired.signal };
	const path = Path.from("room");
	const fetch = subscriber.fetchGroup(path, "video", 0n, {}, consumed);
	await opened(0);
	await answerTrackInfo(streams[0], Version.DRAFT_07);
	await opened(1);
	await streams[1].reading;
	await (await deliver(subscriber, streams[1])).frame(new TextEncoder().encode("old!"));
	const first = await fetch;
	retired.abort(new Error("broadcast identity retired"));
	const cached = await subscriber.fetchGroup(path, "video", 0n, {}, consumed);
	expect(streams.length).toBe(2);
	expect((await first.readFrame())?.payload).toEqual((await cached.readFrame())?.payload);
	first.close();
	cached.close();
	subscriber.close();
});

// Drive discovery and inspect the TRACK request before answering it. Waiting for the
// reader means the whole request has reached the wire, without a clock-based settle.
test("consumes resolve the serving prefix and pin its identity", async () => {
	const { subscriber, announced, send, opened, version } = await routedStream();
	const pool = Path.from("pool");
	const job = Path.from("pool/job");
	const identity = Identity.random();
	await send({ status: "start", suffix: pool, identity, claim: ownClaim(0n) });
	await announced.next();
	const held = subscriber.consume(job);
	const info = held
		.track("video")
		.info()
		.catch(() => {});
	const first = await opened(0);
	await first.reading;
	const reader = new Reader(undefined, new Uint8Array(Buffer.concat(first.written)), version);
	expect(await reader.u53()).toBe(StreamId.Track);
	expect(await Track.decode(reader, version)).toMatchObject({ identity });

	// The more specific source's identity shadows the covering source's.
	const other = Identity.random();
	await send({ status: "start", suffix: job, identity: other, claim: ownClaim(0n) });
	await announced.next();
	const fresh = subscriber.consume(job);
	expect(fresh.closed).not.toBe(held.closed);
	expect(held.closed.peek()).toBeUndefined();
	const freshInfo = fresh
		.track("video")
		.info()
		.catch(() => {});
	const second = await opened(1);
	await second.reading;
	const freshReader = new Reader(undefined, new Uint8Array(Buffer.concat(second.written)), version);
	await freshReader.u53();
	expect(await Track.decode(freshReader, version)).toMatchObject({ identity: other });

	await send({ status: "endedId", id: 1n });
	await announced.next();
	const fallback = subscriber.consume(job);
	expect(fallback.closed).toBe(held.closed);
	expect(subscriber.consume(pool).closed).toBe(subscriber.consume(pool).closed);
	fresh.close();
	held.close();
	fallback.close();
	announced.close();
	subscriber.close();
	await Promise.all([info, freshInfo]);
});

test.each([Version.DRAFT_06, Version.DRAFT_07])(
	"a more specific start replaces an existing consume on %s",
	async (version) => {
		const { subscriber, send, ok, settle } = announceHarness(version);
		const announced = subscriber.wireRoutes();
		await settle();
		await ok();
		const pool = Path.from("pool");
		const job = Path.from("pool/job");
		const claim = claimer(version);
		await send((w) => claim(w, pool, { identity: named(version, "a"), hops: [PUBLISHER_A] }));
		await announced.next();
		const held = subscriber.consume(job);
		await send((w) => claim(w, job, { identity: named(version, "b"), hops: [PUBLISHER_B] }));
		await announced.next();
		const fresh = subscriber.consume(job);
		expect(fresh.closed).not.toBe(held.closed);
		expect(held.closed.peek()).toBeUndefined();
		fresh.close();
		held.close();
		announced.close();
		subscriber.close();
	},
);

// Only a wire without identities: on lite-07 the request pins its identity, which the peer
// answers for whatever else is selected meanwhile.
test.each([Version.DRAFT_05, Version.DRAFT_06])(
	"pending metadata cancels on selection change and a live fallback can request again on %s",
	async (version) => {
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const announced = subscriber.wireRoutes();
		await opened(0);
		const peer = new Writer(
			new WritableStream<Uint8Array>({
				write: (chunk) => streams[0].inbound.enqueue(new Uint8Array(chunk)),
			}),
			version,
		);
		await new AnnounceOk(PEER, 0).encode(peer, version);
		const pool = Path.from("pool");
		const job = Path.from("pool/job");
		await encodeAnnounceBroadcast(peer, { status: "active", suffix: pool, hops: [PUBLISHER_A] }, version);
		await announced.next();
		const held = subscriber.consume(job);
		const pending = held
			.track("pending")
			.info()
			.catch((err: unknown) => err);
		await opened(1);
		await streams[1].reading;
		await encodeAnnounceBroadcast(peer, { status: "active", suffix: job, hops: [PUBLISHER_B] }, version);
		await announced.next();
		expect(await pending).toBeInstanceOf(Error);
		await streams[1].aborted;
		await expect(held.track("during").info()).rejects.toThrow();
		expect(streams.length).toBe(2);
		await encodeAnnounceBroadcast(
			peer,
			version === Version.DRAFT_05 ? { status: "ended", suffix: job } : { status: "endedId", id: 1n },
			version,
		);
		await announced.next();
		const info = held.track("after").info();
		await opened(2);
		await answerTrackInfo(streams[2], version);
		expect((await info).priority).toBe(0);
		held.close();
		announced.close();
		subscriber.close();
	},
);

test("a cancelled queued PROBE open sends no request and leaves its slot to the next open", async () => {
	const { quic, streams, opened } = fakeSession([0]);
	const signal = new Signal<ProbeStats>({});
	const subscriber = new Subscriber(quic, Version.DRAFT_03, toHop(1n), signal);
	const abort = new AbortController();
	const probing = subscriber.runProbe(abort.signal);
	await opened(0);
	abort.abort();
	await probing;
	expect(streams[0].written).toEqual([]);
	streams[0].release();
	await drainReactions();
	expect(streams[0].written).toEqual([]);

	// The next open takes the stream the cancelled one left, rather than another create.
	const again = new AbortController();
	const reprobing = subscriber.runProbe(again.signal);
	await streams[0].writing;
	expect(streams).toHaveLength(1);
	again.abort();
	await reprobing;
	subscriber.close();
});

// Let all queued reactions finish without relying on host timers.
function drainReactions(): Promise<void> {
	return new Promise((resolve) => {
		const channel = new MessageChannel();
		channel.port1.onmessage = () => {
			channel.port1.close();
			channel.port2.close();
			resolve();
		};
		channel.port2.postMessage(null);
	});
}

test("a local unsubscribe owes no SUBSCRIBE_END", async () => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const responseTask = Promise.withResolvers<void>();
	const outcome = responseTask.promise.then(
		() => undefined,
		(err: unknown) => err,
	);
	// TypeScript-private so tests can observe the task without exporting a test hook.
	const internal = subscriber as unknown as { runResponses: (...args: unknown[]) => Promise<void> };
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((...args) => {
		const task = runResponses(...args);
		responseTask.resolve(task);
		return task;
	});
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe({ ranges: [{}] });
	const ordered = track.ordered();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		await (await opened(1)).reading;
		const next = ordered.nextGroup();
		await subscriber.runGroup(
			new Group({ subscribe: 0n, key: 0n }),
			new Reader(
				new ReadableStream({
					start: (controller) => controller.close(),
				}),
				undefined,
				Version.DRAFT_07,
			),
		);
		(await next)?.close();
		ordered.close();
		track.close();
		await streams[1].aborted;
		await drainReactions();
		expect(await outcome).toBeUndefined();
	} finally {
		responses.mockRestore();
		ordered.close();
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// Count the actual source registrations, including promises whose losing race cannot cancel them.
function countChanges(source: Getter<unknown>) {
	const changed = source.changed.bind(source);
	let listeners = 0;
	const register = (fn: (value: unknown) => void) => {
		listeners++;
		let live = true;
		const release = () => {
			if (!live) return;
			live = false;
			listeners--;
		};
		const dispose = changed((value) => {
			release();
			fn(value);
		});
		return () => {
			release();
			dispose();
		};
	};
	const spy = spyOn(source, "changed").mockImplementation(((fn?: (value: unknown) => void) => {
		return fn ? register(fn) : new Promise(register);
	}) as typeof source.changed);
	return { count: () => listeners, restore: () => spy.mockRestore() };
}

test.each(
	[Version.DRAFT_05, Version.DRAFT_06, Version.DRAFT_07].flatMap((version) =>
		["unsubscribe", "reset", "session"].map((stop) => [version, stop] as const),
	),
)("subscription waits release losing signal listeners on %s after %s", async (version, stop) => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const counters: ReturnType<typeof countChanges>[] = [];
	// Observe the accepted producer before its update loop starts, without exporting a test hook.
	const internal = subscriber as unknown as {
		runResponses: (stream: unknown, entry: { track: Producer }) => Promise<void>;
	};
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((stream, entry) => {
		counters.push(
			...[hooks.requested(entry.track), entry.track.demand().wanted, hooks.producerLargest(entry.track)].map(
				countChanges,
			),
		);
		return runResponses(stream, entry);
	});
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	try {
		await opened(0);
		// Timed, since every group stream below carries a timestamp.
		await answerTrackInfo(streams[0], version, 1000);
		await (await opened(1)).reading;
		await drainReactions();
		// The first group starts what watches the copy for good, such as its fills.
		await subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), await groupStream(0, version));
		await drainReactions();
		const before = counters.map((counter) => counter.count());
		expect(before).toHaveLength(3);
		expect(before.every((count) => count > 0)).toBe(true);
		for (let key = 1n; key < 50n; key++) {
			await subscriber.runGroup(new Group({ subscribe: 0n, key: key }), await groupStream(Number(key), version));
			await drainReactions();
		}
		// Quiet subscription and demand signals must not retain a listener per received group.
		expect(counters.map((counter) => counter.count())).toEqual(before);
		if (stop === "unsubscribe") track.close();
		else if (stop === "reset") streams[1].inbound.error(new Error("peer reset"));
		else subscriber.close();
		await drainReactions();
		expect(counters.map((counter) => counter.count())).toEqual([0, 0, 0]);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
		await drainReactions();
		responses.mockRestore();
		for (const counter of counters) counter.restore();
	}
});

test.each([0, 5, 9000])("a received group numbers its frames from transport offset %s", async (frameStart) => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const consumer = broadcast.track("video");
	// History, which places without waiting on the publisher to answer a live join.
	const early = consumer.subscribe({ ranges: [{}] });
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		await (await opened(1)).reading;
		await subscriber.runGroup(
			new Group({ subscribe: 0n, key: 0n, frameStart }),
			await groupStream(1000, version, frameStart),
		);
		const late = consumer.subscribe({ ranges: [{}] });
		try {
			for (const reader of [early, late]) {
				const group = await reader.recvGroup();
				if (!group) throw new Error("no received group");
				expect((await group.readFrameIndex())?.index).toBe(frameStart);
				expect(await group.readFrameIndex()).toBeUndefined();
				group.close();
			}
		} finally {
			late.close();
		}
	} finally {
		early.close();
		broadcast.close();
		subscriber.close();
	}
});

// A group stream carrying one frame at `timestamp` in the track's scale: a zigzag delta from 0
// before lite-07, and on lite-07 none from frame 0, which sits at its group's start, or else an
// unsigned delta from that start (0 here).
async function groupStream(timestamp: number, version: Version = Version.DRAFT_07, frameStart = 0): Promise<Reader> {
	const chunks: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
		version,
	);
	// Lite-07 leads with the size plus one; earlier versions end the header with the size.
	const lengthFirst = hasLengthFirst(version);
	if (lengthFirst) await writer.u53(2);
	if (!lengthFirst) await writer.u62(BigInt(timestamp) * 2n);
	else if (frameStart !== 0) await writer.u62(BigInt(timestamp));
	if (!lengthFirst) await writer.u53(1);
	await writer.write(new Uint8Array([0]));
	return new Reader(
		new ReadableStream({
			start: (controller) => {
				for (const chunk of chunks) controller.enqueue(chunk);
				controller.close();
			},
		}),
		undefined,
		version,
	);
}

// A released lite-05/06 publisher stamps an untimed track's frames with their send time, which a receiver cannot tell
// from media time, so it drops every timestamp: groups keep their wire sequence, in the order they land,
// and each frame carries its group's key.
test.each([Version.DRAFT_05, Version.DRAFT_06])("version %p drops received timestamps", async (version) => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	// Old enough to keep every group, however far behind the newest start.
	const track = broadcast.track("video").subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		await (await opened(1)).reading;
		await subscriber.runGroup(new Group({ subscribe: 0n, key: 4n }), await groupStream(1000, version));
		// Stamped before the group below it.
		await subscriber.runGroup(new Group({ subscribe: 0n, key: 5n }), await groupStream(500, version));
		// Lands below group 5 but stamped after it.
		await subscriber.runGroup(new Group({ subscribe: 0n, key: 3n }), await groupStream(2000, version));
		const got = [];
		for (let i = 0; i < 3; i++) {
			const group = await track.recvGroup();
			const frame = await group?.readFrame();
			got.push([group?.start, frame?.payload.length, frame?.timestamp?.value]);
		}
		expect(got).toEqual([
			[5n, 1, 5],
			[4n, 1, 4],
			[3n, 1, 3],
		]);
		expect((await track.info()).timescale).toBeNull();
		expect(track.closed.peek()).toBeUndefined();
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

test("a publisher FIN without SUBSCRIBE_END still violates an open subscription", async () => {
	const { quic, streams, opened, closes } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		await (await opened(1)).reading;
		streams[1].inbound.close();
		expect(await track.closed).toBeInstanceOf(ProtocolViolation);
		expect((track.closed.peek() as Error).message).toBe("subscribe stream ended without SUBSCRIBE_END");
		await drainReactions();
		expect(closes.map((info) => info?.closeCode)).toEqual([SessionCode.ProtocolViolation]);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// Our SUBSCRIBE carries one range, which follows the live edge: a lite-07 SUBSCRIBE_START for a Range
// ID never assigned, a second one for the range, or one not knowing where the edge is, is malformed.
test.each([
	["an unassigned range", [{ id: 1n, start: 0n, largest: "empty" }]],
	[
		"a range twice",
		[
			{ id: 0n, start: 0n, largest: "empty" },
			{ id: 0n, start: 0n, largest: "empty" },
		],
	],
	["no edge for a live range", [{ id: 0n, start: 0n, largest: "unknown" }]],
] as const)("a lite-07 SUBSCRIBE_START for %s violates the protocol", async (_, starts) => {
	const { quic, streams, opened, closes } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		const request = await opened(1);
		await request.reading;
		await respond(
			request,
			Version.DRAFT_07,
			starts.map((start) => ({ start: new SubscribeStart(start) })),
		);
		expect(await track.closed).toBeInstanceOf(ProtocolViolation);
		await drainReactions();
		expect(closes.map((info) => info?.closeCode)).toEqual([SessionCode.ProtocolViolation]);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A burst of lite-07 SUBSCRIBE_STARTs read together, as one per range of a wide SUBSCRIBE arrives, is
// recorded whole and applied once: each application walks every range, so one per START would cost
// the square of the ranges. Mirrors the Rust `ServeLoop` draining a burst before `apply_starts`.
test("a burst of lite-07 SUBSCRIBE_STARTs is applied once", async () => {
	const version = Version.DRAFT_07;
	const count = 16;
	const ranges = Array.from({ length: count }, (_, i) => ({ start: BigInt(i * 10), end: BigInt(i * 10 + 1) }));
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe({ ranges });
	const timeStarts = hooks.timeStarts;
	let applied = 0;
	hooks.timeStarts = (...args) => {
		applied++;
		return timeStarts(...args);
	};
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		expect((await Subscribe.decode(sent, version)).ranges).toHaveLength(count);
		await request.reading;
		// One chunk, as a transport read hands over what arrived together.
		const chunks: Uint8Array[] = [];
		const writer = new Writer(
			new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
			version,
		);
		for (const [i, range] of ranges.entries())
			await encodeSubscribeResponse(
				writer,
				{ start: answer(version, range.start, BigInt(i), "unknown") },
				version,
			);
		applied = 0;
		request.inbound.enqueue(concat(chunks));
		await drainReactions();
		expect(hooks.sourceStart(track)).toBe(0n);
		expect(applied).toBe(1);
	} finally {
		hooks.timeStarts = timeStarts;
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// An empty START resolves the feed's start, and a range an update adds leaves it pending until its
// SUBSCRIBE_START says where that range starts, which the feed then starts from.
test("a widened range's SUBSCRIBE_START resolves the feed's start", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe({ ranges: [{ start: 0n, end: 0n }] });
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sent, version);
		await request.reading;
		expect(hooks.sourceStart(track)).toBe("pending");
		await respond(request, version, [{ start: answer(version, undefined) }]);
		await drainReactions();
		expect(hooks.sourceStart(track)).not.toBe("pending");
		track.update({ ranges: [{ start: 0n, end: 1n }] });
		// The feed goes pending before the update is written, so reading it waits for both.
		const update = await SubscribeUpdate.decode(sent, version);
		expect(hooks.sourceStart(track)).toBe("pending");
		// The widened range retires Range ID 0 and takes the next one.
		expect(update.remove).toEqual([0n]);
		expect(update.ranges).toHaveLength(1);
		// Nothing the reader names lies under it, which a fill would be asked for at once.
		await respond(request, version, [{ start: answer(version, 0n, 1n) }]);
		await drainReactions();
		expect(hooks.sourceStart(track)).toBe(0n);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A reader joining a copy whose oldest range already covers its time gets no start of its own from
// that range, so the copy asks its upstream with a probe, a range of its own from the time, and
// retires it once the answer places the reader. Mirrors the Rust
// `a_received_copy_places_no_time_start_by_another_range`.
test("a lite-07 copy asks upstream for a time start it cannot place", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const oldest = broadcast.track("video").subscribe(withMax({ delay: { max: null } }));
	let reader: ReturnType<typeof oldest.fork> | undefined;
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sent, version);
		await request.reading;
		// The oldest group's range starts at 5, which may have expired a group at or before 3.
		await respond(request, version, [{ start: answer(version, 5n) }]);
		await drainReactions();
		reader = oldest.fork(withMax({ delay: { max: null }, ranges: [{ start: 3n }] }));
		const probe = await SubscribeUpdate.decode(sent, version);
		expect(probe.remove ?? []).toEqual([]);
		expect(probe.ranges).toEqual([{ start: { time: 3n }, end: { time: 3n } }]);
		// Answered past its time: the range from 3 starts at 5, whatever older groups the copy holds.
		await respond(request, version, [{ start: answer(version, 5n, 1n) }]);
		await drainReactions();
		expect(hooks.servingResolved(reader)).toEqual([{ start: 5n, end: undefined, floored: true }]);
		const retired = await SubscribeUpdate.decode(sent, version);
		expect(retired.remove).toEqual([1n]);
	} finally {
		reader?.close();
		oldest.close();
		broadcast.close();
		subscriber.close();
	}
});

// The publisher retracted the group it placed a time at, so a reader waiting on that time gets a probe
// afresh: beside the demand range that named the group, or in place of the probe that did. Mirrors the
// Rust `a_retracted_answer_is_asked_again`.
for (const by of ["demand", "probe"] as const) {
	test(`a lite-07 copy asks again for a time its ${by} range placed at a retracted group`, async () => {
		const version = Version.DRAFT_07;
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const broadcast = subscriber.consume(Path.from("room"));
		const seek = withMax({ delay: { max: null }, ranges: [{ start: 3n }] });
		const first = broadcast.track("video").subscribe(by === "demand" ? seek : withMax({ delay: { max: null } }));
		const probe = { start: { time: 3n }, end: { time: 3n } };
		let reader: ReturnType<typeof first.fork> | undefined;
		try {
			await opened(0);
			await answerTrackInfo(streams[0], version);
			const request = await opened(1);
			const sent = new Reader(request.outbound, undefined, version);
			expect(await sent.u53()).toBe(StreamId.Subscribe);
			await Subscribe.decode(sent, version);
			await request.reading;
			const group = await deliver(subscriber, request, 0n, 2n);
			await group.frame(new Uint8Array([1]));
			await drainReactions();
			const skip = { skip: new SubscribeSkip({ start: 2n, end: 3n }) };
			if (by === "probe") {
				reader = first.fork(seek);
				expect((await SubscribeUpdate.decode(sent, version)).ranges).toEqual([probe]);
				// Retracted before the reader it placed stops asking.
				await respond(request, version, [{ start: answer(version, 2n, 1n) }, skip]);
				const again = await SubscribeUpdate.decode(sent, version);
				expect([again.remove, again.ranges]).toEqual([[1n], [probe]]);
			} else {
				await respond(request, version, [skip]);
				await drainReactions();
				reader = first.fork(seek);
				const again = await SubscribeUpdate.decode(sent, version);
				expect([again.remove ?? [], again.ranges]).toEqual([[], [probe]]);
			}
			// Where the group below ends, which may be the retracted start, places the reader.
			const id = by === "probe" ? 2n : 1n;
			await respond(request, version, [{ start: answer(version, 2n, id) }]);
			await drainReactions();
			expect(hooks.servingResolved(reader)).toMatchObject([{ start: 2n, floored: true }]);
			expect((await SubscribeUpdate.decode(sent, version)).remove).toEqual([id]);
		} finally {
			reader?.close();
			first.close();
			broadcast.close();
			subscriber.close();
		}
	});
}

// Two ranges ask from one time, and the reset retracting the group both start at overtakes the second's
// answer. That answer places nobody, so a later reader starts at the group below. Mirrors the Rust
// `a_late_answer_does_not_restore_a_retracted_start`.
test("a lite-07 copy ignores a late answer naming a retracted group", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const seek = (end: bigint | undefined, priority: number) =>
		withMax({ priority, delay: { max: null }, ranges: [{ start: 3n, end }] });
	const bounded = broadcast.track("video").subscribe(seek(5n, 1));
	const readers: ReturnType<typeof bounded.fork>[] = [];
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sent, version);
		await request.reading;
		readers.push(bounded.fork(seek(undefined, 0)));
		const added = await SubscribeUpdate.decode(sent, version);
		expect([added.remove ?? [], added.ranges]).toEqual([[], [{ start: { time: 3n } }]]);
		const group = await deliver(subscriber, request, 0n, 2n);
		await group.frame(new Uint8Array([1]));
		await drainReactions();
		await respond(request, version, [{ skip: new SubscribeSkip({ start: 2n, end: 3n }) }]);
		await drainReactions();
		await respond(request, version, [{ start: answer(version, 2n, 1n) }]);
		await drainReactions();

		const later = bounded.fork(seek(3n, 0));
		readers.push(later);
		await drainReactions();
		expect(hooks.servingResolved(later)).toEqual([undefined]);
		const probe = await SubscribeUpdate.decode(sent, version);
		expect(probe.ranges).toMatchObject([{ start: { time: 3n }, end: { time: 3n } }]);
		await respond(request, version, [{ start: answer(version, 1n, 2n) }]);
		await drainReactions();
		expect(hooks.servingResolved(later)).toMatchObject([{ start: 1n }]);
	} finally {
		for (const reader of readers) reader.close();
		bounded.close();
		broadcast.close();
		subscriber.close();
	}
});

// With no room left for another skip, the copy forgets one below the rest as soon as it hears it. A late
// answer still places nobody at the group it retracts, and a time asked afresh is placed where its publisher
// says again, however often it skips the group. Mirrors the Rust
// `a_skip_forgotten_at_once_still_withdraws_its_answers`.
test("a lite-07 copy ignores an answer naming a group whose skip it had no room to remember", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const seek = (end: bigint | undefined, priority: number) =>
		withMax({ priority, delay: { max: null }, ranges: [{ start: 3n, end }] });
	const bounded = broadcast.track("video").subscribe(seek(5n, 1));
	const readers: ReturnType<typeof bounded.fork>[] = [];
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sent, version);
		await request.reading;
		const later = Array.from({ length: 2_000 }, (_, i) => {
			const start = 10_000n + 2n * BigInt(i);
			return { skip: new SubscribeSkip({ start, end: start + 1n }) };
		});
		await respond(request, version, later);
		readers.push(bounded.fork(seek(undefined, 0)));
		await SubscribeUpdate.decode(sent, version);
		const group = await deliver(subscriber, request, 0n, 2n);
		await group.frame(new Uint8Array([1]));
		await drainReactions();
		const waiting = bounded.fork(seek(3n, 0));
		readers.push(waiting);
		const skip = { skip: new SubscribeSkip({ start: 2n, end: 3n }) };
		const probe = [{ start: { time: 3n }, end: { time: 3n } }];
		expect((await SubscribeUpdate.decode(sent, version)).ranges).toMatchObject(probe);
		await respond(request, version, [skip]);
		await drainReactions();
		expect(waiting.isSkipped(2n, 3n)).toBe(false);
		await respond(request, version, [{ start: answer(version, 2n, 1n) }]);
		await drainReactions();
		expect(hooks.servingResolved(waiting)).toEqual([undefined]);

		// The skips forgotten first cast doubt on the first answer, so a probe asked before the group was
		// skipped is out already, and its answer goes with the group.
		await respond(request, version, [{ start: answer(version, 2n, 2n) }]);
		await drainReactions();
		expect(hooks.servingResolved(waiting)).toEqual([undefined]);
		// Where the group below ends, which the publisher skips again as it answers.
		expect((await SubscribeUpdate.decode(sent, version)).ranges).toMatchObject(probe);
		await respond(request, version, [{ start: answer(version, 2n, 3n) }, skip]);
		await drainReactions();
		expect(hooks.servingResolved(waiting)).toMatchObject([{ start: 2n }]);
	} finally {
		for (const reader of readers) reader.close();
		bounded.close();
		broadcast.close();
		subscriber.close();
	}
});

// A lite-07 copy with no room left for another skip, so it forgets any below the rest as soon as it hears it,
// and a reader waiting on time 3.
async function forgetful() {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const seek = (end: bigint | undefined, priority: number) =>
		withMax({ priority, delay: { max: null }, ranges: [{ start: 3n, end }] });
	const first = broadcast.track("video").subscribe(seek(undefined, 0));
	const readers = [first];
	await opened(0);
	await answerTrackInfo(streams[0], version);
	const request = await opened(1);
	const sent = new Reader(request.outbound, undefined, version);
	expect(await sent.u53()).toBe(StreamId.Subscribe);
	await Subscribe.decode(sent, version);
	await request.reading;
	const skip = (key: bigint) => ({ skip: new SubscribeSkip({ start: key, end: key + 1n }) });
	const say = async (...messages: SubscribeResponse[]) => {
		await respond(request, version, messages);
		await drainReactions();
	};
	await say(...Array.from({ length: 1_025 }, (_, i) => skip(10_000n + 2n * BigInt(i))));
	return {
		first,
		skip,
		say,
		answer: (id: bigint, start: bigint) => ({ start: answer(version, start, id) }),
		update: () => SubscribeUpdate.decode(sent, version),
		fork: (end: bigint | undefined, priority = 0) => {
			const reader = first.fork(seek(end, priority));
			readers.push(reader);
			return reader;
		},
		close: () => {
			for (const reader of readers) reader.close();
			broadcast.close();
			subscriber.close();
		},
	};
}

// A forgotten skip above a group that is still open casts doubt on the answer naming it, so its time is asked
// again. The same answer then stands, but only until the publisher retracts that group too: later readers
// start at the group below. Mirrors the Rust `a_doubted_answer_still_goes_with_its_group`.
test("a lite-07 copy withdraws an answer it doubted before once its group is skipped too", async () => {
	const copy = await forgetful();
	const probe = { start: { time: 3n }, end: { time: 3n } };
	try {
		await copy.say(copy.skip(5n));
		await copy.say(copy.answer(0n, 2n));
		expect(hooks.servingResolved(copy.first)).toEqual([undefined]);
		expect((await copy.update()).ranges).toEqual([probe]);
		// A range of a reader's own, which stays once its readers are placed, as a probe does not.
		copy.fork(4n, 1);
		expect((await copy.update()).ranges).toMatchObject([{ start: { time: 3n }, end: { time: 4n } }]);
		await copy.say(copy.answer(1n, 2n), copy.answer(2n, 2n));
		expect(hooks.servingResolved(copy.first)).toMatchObject([{ start: 2n }]);
		// Skipping any other group leaves the answer standing.
		await copy.say(copy.skip(6n));
		expect(hooks.servingResolved(copy.fork(3n))).toMatchObject([{ start: 2n }]);

		await copy.say(copy.skip(2n));
		const later = copy.fork(3n);
		await drainReactions();
		expect(hooks.servingResolved(later)).toEqual([undefined]);
		let update = await copy.update();
		while (!update.ranges?.length) update = await copy.update();
		expect(update.ranges).toMatchObject([probe]);
		await copy.say(copy.answer(3n, 1n));
		expect(hooks.servingResolved(later)).toMatchObject([{ start: 1n }]);
	} finally {
		copy.close();
	}
});

// Skips the copy forgets keep landing between each question and its answer. The time is asked again only once
// while none of them names the group answered, and once more when one does, however often the publisher skips
// it again. Mirrors the Rust `forgotten_skips_ask_a_time_again_a_bounded_number_of_times`.
test.each([
	[[5n], 2],
	[[5n, 2n], 3],
] as const)("a lite-07 copy asks a time a bounded number of times as it forgets skips of %p", async (keys, asks) => {
	const copy = await forgetful();
	const skips = keys.map(copy.skip);
	try {
		for (let id = 0; id < asks; id++) {
			if (id > 0) expect((await copy.update()).ranges).toMatchObject([{ start: { time: 3n } }]);
			expect(hooks.servingResolved(copy.first)).toEqual([undefined]);
			await copy.say(...skips);
			await copy.say(copy.answer(BigInt(id), 2n));
		}
		expect(hooks.servingResolved(copy.first)).toMatchObject([{ start: 2n }]);
		await copy.say(...skips);
		expect(hooks.servingResolved(copy.first)).toMatchObject([{ start: 2n }]);
	} finally {
		copy.close();
	}
});

// The reset retracting a group overtakes the only answer naming it, or the group is skipped before any of it
// arrives, so nothing the copy held or heard first says the answer is stale. A reader still starts at the
// group below, asked afresh. Mirrors the Rust `an_answer_naming_a_skipped_group_is_asked_again`.
for (const order of ["skip then answer", "answer then skip"] as const) {
	test(`a lite-07 copy asks again for a time placed at a group it never held: ${order}`, async () => {
		const version = Version.DRAFT_07;
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const broadcast = subscriber.consume(Path.from("room"));
		const first = broadcast.track("video").subscribe(withMax({ delay: { max: null }, ranges: [{ start: 3n }] }));
		let later: ReturnType<typeof first.fork> | undefined;
		try {
			await opened(0);
			await answerTrackInfo(streams[0], version);
			const request = await opened(1);
			const sent = new Reader(request.outbound, undefined, version);
			expect(await sent.u53()).toBe(StreamId.Subscribe);
			await Subscribe.decode(sent, version);
			await request.reading;
			const messages = [{ skip: new SubscribeSkip({ start: 2n, end: 3n }) }, { start: answer(version, 2n) }];
			if (order === "answer then skip") messages.reverse();
			for (const message of messages) {
				await respond(request, version, [message]);
				await drainReactions();
			}
			later = first.fork(withMax({ delay: { max: null }, ranges: [{ start: 3n, end: 3n }] }));
			await drainReactions();
			expect(hooks.servingResolved(later)).toEqual([undefined]);
			const probe = await SubscribeUpdate.decode(sent, version);
			expect(probe.ranges).toEqual([{ start: { time: 3n }, end: { time: 3n } }]);
			await respond(request, version, [{ start: answer(version, 1n, 1n) }]);
			await drainReactions();
			expect(hooks.servingResolved(later)).toMatchObject([{ start: 1n }]);
		} finally {
			later?.close();
			first.close();
			broadcast.close();
			subscriber.close();
		}
	});
}

// A probe asks on behalf of the demand's readers, at the demand's priority and order, so a
// background copy's probe never promotes its groups above other traffic. Mirrors the Rust
// `wanted_probes` caller.
test("a lite-07 copy's probe carries the demand's policy", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const oldest = broadcast.track("video").subscribe(withMax({ priority: -10, delay: { max: null } }));
	let reader: ReturnType<typeof oldest.fork> | undefined;
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sent, version);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 5n) }]);
		await drainReactions();
		reader = oldest.fork(withMax({ priority: -10, delay: { max: null }, ranges: [{ start: 3n }] }));
		const probe = await SubscribeUpdate.decode(sent, version);
		expect(probe.ranges).toEqual([{ start: { time: 3n }, end: { time: 3n }, priority: -10 }]);
	} finally {
		reader?.close();
		oldest.close();
		broadcast.close();
		subscriber.close();
	}
});

// A range the publisher answers with no group to deliver lands none of its groups, so the copy is
// told, and an ordered read holds no later group back for its time. Only one whose end takes in its
// time says so, as one following the live edge does: its publisher answers it empty only once the
// track ended, so no group containing its time is left. Mirrors the Rust
// `an_open_range_answered_empty_places_its_time`.
test("a lite-07 range answered empty is reported only for a range reaching its time", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const reported: (readonly [bigint, bigint | Error | undefined])[][] = [];
	const timeStarts = hooks.timeStarts;
	hooks.timeStarts = (producer, starts) => {
		reported.push([...starts]);
		timeStarts(producer, starts);
	};
	const track = broadcast.track("video").subscribe({ ranges: [{ start: 10n, end: 20n }, { start: 30n }] });
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [
			{ start: answer(version, undefined, 0n) },
			{ start: answer(version, undefined, 1n) },
		]);
		await drainReactions();
		expect(reported.at(-1)).toEqual([
			[10n, undefined],
			[30n, undefined],
		]);
	} finally {
		hooks.timeStarts = timeStarts;
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A demand range added once the live feed started leaves its declared start standing while
// unanswered when it can't start below it, rather than make it pending for a round trip. Mirrors the
// Rust `a_range_added_past_the_feed_start_keeps_it_declared`.
test("a range added past the feed start keeps it declared", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const declared: (bigint | null | undefined)[] = [];
	const startTrack = hooks.startTrack;
	hooks.startTrack = (producer, served) => {
		declared.push(served.start);
		startTrack(producer, served);
	};
	const track = broadcast.track("video").subscribe({ ranges: [{ start: 10n, end: 12n }] });
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sent, version);
		await request.reading;
		await respond(request, version, [
			{ start: answer(version, 10n, 0n, { position: { group: 12n, frame: 0 }, ended: false }) },
		]);
		await drainReactions();
		expect(declared.at(-1)).toBe(10n);
		track.update({ ranges: [{ start: 10n, end: 12n }, { start: 20n }] });
		const added = await SubscribeUpdate.decode(sent, version);
		expect(added.ranges).toEqual([{ start: { time: 20n } }]);
		expect(declared.at(-1)).toBe(10n);
	} finally {
		hooks.startTrack = startTrack;
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A time range or live join the publisher has yet to place waits on nothing of its own once another of
// the demand's is answered, or one asked after it was, so it feeds nothing while the route still owes what
// it may deliver. Beside only an older answer to a range retired since, it is all that feeds the copy.
// Mirrors the Rust
// `an_unplaced_range_holds_back_reads_only_alone`.
test.each([
	["time", { start: 20n }],
	["live", { start: { live: { min: null, max: Duration.ZERO } } }],
] as const)("an unplaced %s range holds back reads only alone", async (_, joins) => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const fed = (key: bigint, runs: readonly Run[] | undefined) =>
		runs?.some((run) => run.start <= key && key < run.end) ?? false;
	let declared: { feed?: readonly Run[]; unplaced?: readonly Run[] } = {};
	const startTrack = hooks.startTrack;
	hooks.startTrack = (producer, served) => {
		declared = served;
		startTrack(producer, served);
	};
	const placement = () => [fed(25n, declared.feed), fed(25n, declared.unplaced)];
	const held = { start: 10n, end: 12n };
	const track = broadcast.track("video").subscribe({ ranges: [held] });
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sent, version);
		await request.reading;
		expect(fed(11n, declared.feed)).toBe(true);
		const largest: Edge = { position: { group: 12n, frame: 0 }, ended: false };
		await respond(request, version, [{ start: answer(version, 10n, 0n, largest) }]);
		await drainReactions();
		// Joining after the answered range.
		track.update({ ranges: [held, joins] });
		await SubscribeUpdate.decode(sent, version);
		expect(placement()).toEqual([false, true]);
		expect(fed(11n, declared.feed)).toBe(true);
		// The answered range retires, which leaves the join alone.
		track.update({ ranges: [joins] });
		await SubscribeUpdate.decode(sent, version);
		expect(placement()).toEqual([true, false]);
		// The publisher answering one asked after it says it holds the join back, even once that retires.
		track.update({ ranges: [joins, held] });
		await SubscribeUpdate.decode(sent, version);
		expect(placement()).toEqual([true, false]);
		await respond(request, version, [{ start: answer(version, 10n, 2n, largest) }]);
		await drainReactions();
		expect(placement()).toEqual([false, true]);
		track.update({ ranges: [joins] });
		await SubscribeUpdate.decode(sent, version);
		expect(placement()).toEqual([false, true]);
	} finally {
		hooks.startTrack = startTrack;
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// An answered fill says nothing of a range the publisher has yet to place: that range is still all that
// feeds the copy, so a read of history waits for it. Mirrors the Rust
// `an_unplaced_range_holds_back_reads_only_alone`.
test("an answered fill does not hold back an unplaced range", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const starts = spyOn(hooks, "startTrack");
	const video = broadcast.track("video");
	const track = video.subscribe({ ranges: [{ start: 10n, end: 12n }] });
	let fetch: Promise<unknown> | undefined;
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sent, version);
		await request.reading;
		const placement = () => {
			const declared = starts.mock.calls.at(-1)?.[1];
			return [declared?.feed, declared?.unplaced];
		};
		const largest: Edge = { position: { group: 12n, frame: 0 }, ended: false };
		await respond(request, version, [{ start: answer(version, 10n, 0n, largest) }]);
		await drainReactions();
		track.update({ ranges: [{ start: 20n }] });
		await SubscribeUpdate.decode(sent, version);
		// The largest group known bounds where the time falls.
		const unplaced = { start: 12n, end: UNBOUNDED };
		expect(placement()).toEqual([[unplaced], []]);
		fetch = video.fetchGroup(5n).catch((err: unknown) => err);
		const update = await SubscribeUpdate.decode(sent, version);
		// The fetch's own range, then its fill, which alone is answered.
		expect(update.ranges?.map(({ start }) => start?.absolute)).toEqual([5n, 5n]);
		await respond(request, version, [{ start: answer(version, 5n, 3n, largest) }]);
		await drainReactions();
		expect(placement()).toEqual([[{ start: 5n, end: 6n }, unplaced], []]);
	} finally {
		starts.mockRestore();
		track.close();
		broadcast.close();
		subscriber.close();
		await fetch;
	}
});

// A live range asking the latest group alone is never widened in place: the answer it holds names
// nothing older, and a 0.22.x publisher pins the range there, so reaching back takes a Range of its
// own. One already reaching back is retuned, keeping its answer. Mirrors the Rust
// `a_latest_range_widened_is_asked_afresh`.
test("a latest range widened is asked afresh", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const within = (max: number) => ({ ranges: [{ start: { live: { min: null, max: Duration.millis(max) } } }] });
	const track = broadcast.track("video").subscribe(within(0));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		expect((await Subscribe.decode(sent, version)).ranges).toEqual([live(0)]);
		await request.reading;
		const largest: Edge = { position: { group: 20n, frame: 1 }, ended: false };
		await respond(request, version, [{ start: answer(version, 20n, 0n, largest) }]);
		await drainReactions();
		const start = () => hooks.servingResolved(track)[0]?.start;
		expect(start()).toBe(20n);

		track.update(within(100));
		const widened = await SubscribeUpdate.decode(sent, version);
		expect([widened.remove, widened.ranges, widened.retune]).toEqual([[0n], [live(100)], []]);
		// The latest group is not the oldest.
		expect(start()).toBeUndefined();
		await respond(request, version, [{ start: answer(version, 18n, 1n, largest) }]);
		await drainReactions();
		expect(start()).toBe(18n);

		track.update(within(500));
		const retuned = await SubscribeUpdate.decode(sent, version);
		expect([retuned.remove, retuned.ranges]).toEqual([[], []]);
		expect(retuned.retune).toEqual([[1n, { priority: 0, order: "descending", max: 500 }]]);
		// Its answer names every group held.
		expect(start()).toBe(18n);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A placed join starts no lower than its position, whatever max age it asks, so its answer never
// places a reader from that time: a group before it may still contain the time. Mirrors the Rust
// `a_placed_join_answers_for_no_history`.
for (const [max, retuned] of [
	[Duration.ZERO, undefined],
	[null, undefined],
	[null, "before"],
	[null, "after"],
] as const) {
	const name = `${max === null ? "none" : "0"}${retuned ? `, retuned from 0 ${retuned} its answer,` : ""}`;
	test(`a placed join with max ${name} answers for no history`, async () => {
		const version = Version.DRAFT_07;
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const broadcast = subscriber.consume(Path.from("room"));
		const reported: (readonly [bigint, bigint | Error | undefined])[][] = [];
		const timeStarts = hooks.timeStarts;
		hooks.timeStarts = (producer, starts) => {
			reported.push([...starts]);
			timeStarts(producer, starts);
		};
		const asked = (max: Duration | null) => ({
			ranges: [{ start: { live: { min: null, max } } }],
			placed: new Map([[0, 10n]]),
		});
		const track = broadcast.track("video").subscribe(asked(retuned ? Duration.ZERO : max));
		try {
			await opened(0);
			await answerTrackInfo(streams[0], version);
			const request = await opened(1);
			await request.reading;
			const retune = async () => {
				track.update(asked(max));
				await drainReactions();
			};
			if (retuned === "before") await retune();
			await respond(request, version, [
				{ start: answer(version, 20n, 0n, { position: { group: 20n, frame: 0 }, ended: false }) },
			]);
			await drainReactions();
			if (retuned === "after") await retune();
			expect(reported.at(-1)).toEqual([]);
		} finally {
			hooks.timeStarts = timeStarts;
			track.close();
			broadcast.close();
			subscriber.close();
		}
	});
}

// A lite-07 stale (OLD) drop accounts for its groups for good, whichever of it and a group's stream
// lands first: an update owes none of them again, and a group still arriving, such as one another
// subscription sharing the copy delivers, is never aborted by the drop.
test("a stale drop accounts for its groups for good on lite-07", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	type Entry = {
		track: Producer;
		tail: {
			covers(start: bigint, end: bigint): boolean;
			open(key: bigint, last?: () => Instant): { done(): void };
		};
	};
	let entry: Entry | undefined;
	const internal = subscriber as unknown as {
		runResponses: (stream: unknown, entry: Entry) => Promise<void>;
	};
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((stream, captured) => {
		entry = captured;
		return runResponses(stream, captured);
	});
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe(withMax({ delay: { max: Duration.millis(500) } }));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const stream = await opened(1);
		await stream.reading;
		const send = async (...resps: SubscribeResponse[]) => {
			const chunks: Uint8Array[] = [];
			const writer = new Writer(
				new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
				version,
			);
			for (const resp of resps) await encodeSubscribeResponse(writer, resp, version);
			for (const chunk of chunks) stream.inbound.enqueue(chunk);
			await drainReactions();
		};
		const old = (key: bigint): SubscribeResponse => ({
			old: new SubscribeOld({ start: key, end: key + 1n, maxAge: 1000 }),
		});
		// A group stream's header: the tail accounts for it, and the track holds the group.
		const arrive = (key: bigint) => {
			if (!entry) throw new Error("no subscription");
			const read = entry.tail.open(key, () => Instant.ZERO);
			return { group: hooks.receiveGroup(entry.track, { start: key, offset: 0 }), read };
		};

		await send({ start: answer(version, 0n) });
		// OLD, then the group, which finishes.
		await send(old(1n));
		const one = arrive(1n);
		one.group.finish();
		one.read.done();
		// The group first, still arriving when its OLD lands.
		const two = arrive(2n);
		await send(old(2n));
		// OLD, then the group, still arriving at the update.
		await send(old(3n));
		const three = arrive(3n);
		// OLD, and no group.
		await send(old(4n));
		if (!entry) throw new Error("no subscription");

		track.update(withMax({ priority: 1, delay: { max: Duration.millis(500) } }));
		await drainReactions();
		expect(entry.tail.covers(1n, 5n)).toBe(true);
		// A stream of our subscription parked on another copy stops on OLD without
		// taking that copy over or aborting it.
		const other = hooks.receiveGroup(entry.track, { start: 5n, offset: 0 });
		const parked = handStream(version);
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 5n }), parked.reader);
		await send(old(5n));
		expect(parked.stopped()).toMatchObject({ code: StreamCode.Old });
		await running;
		expect(other.closed.peek()).toBeUndefined();
		other.finish();
		expect(two.group.closed.peek()).toBeUndefined();
		expect(three.group.closed.peek()).toBeUndefined();
		two.read.done();
		three.read.done();
	} finally {
		responses.mockRestore();
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A lite-07 stale (OLD) drop is recorded under the max age it names, never the narrowest the
// subscription asked, and one judged under the publisher's own settles every reader. Mirrors the
// Rust `an_update_reopens_no_stale_drop`.
test("a stale drop is recorded under the max age it names on lite-07", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const recorded: [bigint, bigint, number | undefined][] = [];
	const dropTrackGroups = hooks.dropTrackGroups;
	const spy = spyOn(hooks, "dropTrackGroups").mockImplementation((track, start, end, hole) => {
		recorded.push([start, end, hole.maxAge]);
		return dropTrackGroups(track, start, end, hole);
	});
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe(withMax({ delay: { max: Duration.millis(500) } }));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		await request.reading;
		await respond(request, version, [{ start: answer(version, 0n) }]);
		await respond(request, version, [
			{ old: new SubscribeOld({ start: 1n, end: 3n, maxAge: 500 }) },
			{ old: new SubscribeOld({ start: 4n, end: 5n, maxAge: 5000 }) },
		]);
		await drainReactions();
		expect(recorded).toEqual([
			[1n, 3n, 500],
			[4n, 5n, 5000],
		]);
	} finally {
		spy.mockRestore();
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A lite-07 copy records the narrowest live join its subscription asked, before each SUBSCRIBE or
// update reaches the wire, so a group its stream resets as too old stands only for a reader no wider.
// Mirrors the Rust `a_copy_records_the_narrowest_budget_its_upstream_may_judge_under`.
test("a copy records the narrowest budget its upstream may judge under on lite-07", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe(withMax({ delay: { max: Duration.millis(500) } }));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const stream = await opened(1);
		const sent = new Reader(stream.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		await Subscribe.decode(sent, version);
		await stream.reading;
		expect(hooks.judgedUnder(track)).toBe(500);

		// Each update is sent only once the previous write is credited, which may take tasks, so wait
		// for it on the wire: the budget narrows before its update is written. Each retunes the live
		// join's max in place.
		track.update(withMax({ delay: { max: Duration.millis(5000) } }));
		expect((await SubscribeUpdate.decode(sent, version)).retune?.[0]?.[1].max).toBe(5000);
		expect(hooks.judgedUnder(track)).toBe(500);
		track.update(withMax({ delay: { max: Duration.millis(200) } }));
		expect((await SubscribeUpdate.decode(sent, version)).retune?.[0]?.[1].max).toBe(200);
		expect(hooks.judgedUnder(track)).toBe(200);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A SKIP, or any final drop, that follows an OLD drop of the same groups replaces it in the copy:
// the groups stay accounted for through an update, and the skip stays final. Mirrors Rust.
test("a skip or final drop replaces an earlier stale one on lite-07", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	type Entry = { track: Producer; tail: { covers(start: bigint, end: bigint): boolean } };
	let entry: Entry | undefined;
	const internal = subscriber as unknown as {
		runResponses: (stream: unknown, entry: Entry) => Promise<void>;
	};
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((stream, captured) => {
		entry = captured;
		return runResponses(stream, captured);
	});
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe(withMax({ delay: { max: Duration.millis(500) } }));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const stream = await opened(1);
		await stream.reading;
		const chunks: Uint8Array[] = [];
		const writer = new Writer(
			new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
			version,
		);
		const old = (start: bigint, end: bigint): SubscribeResponse => ({
			old: new SubscribeOld({ start, end, maxAge: 1000 }),
		});
		for (const resp of [
			{ start: answer(version, 0n) },
			old(1n, 3n),
			old(4n, 5n),
			{ skip: new SubscribeSkip({ start: 1n, end: 3n }) },
			{ drop: new SubscribeDrop({ start: 4n, end: 5n }) },
		] satisfies SubscribeResponse[]) {
			await encodeSubscribeResponse(writer, resp, version);
		}
		for (const chunk of chunks) stream.inbound.enqueue(chunk);
		await drainReactions();
		if (!entry) throw new Error("no subscription");

		track.update(withMax({ priority: 1, delay: { max: Duration.millis(500) } }));
		await drainReactions();
		expect(entry.tail.covers(1n, 3n)).toBe(true);
		expect(entry.tail.covers(4n, 5n)).toBe(true);
		// Still skipped after the update.
		expect(() => hooks.createEmpty(entry?.track as Producer, 1n)).toThrow(Skipped);
	} finally {
		responses.mockRestore();
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A SKIP replaces an earlier final DROP of the same groups too: "never produced" is the most
// authoritative verdict. A later DROP leaves the skip in place, and a SKIP naming a group that
// arrived keeps the group, logging a protocol error without ending the session. Mirrors Rust.
test("a skip replaces a final drop but not a cached group on lite-07", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	type Entry = { track: Producer; tail: { covers(start: bigint, end: bigint): boolean } };
	let entry: Entry | undefined;
	const internal = subscriber as unknown as {
		runResponses: (stream: unknown, entry: Entry) => Promise<void>;
	};
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((stream, captured) => {
		entry = captured;
		return runResponses(stream, captured);
	});
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe(withMax({ delay: { max: Duration.millis(500) } }));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const stream = await opened(1);
		await stream.reading;
		const send = async (resps: SubscribeResponse[]) => {
			const chunks: Uint8Array[] = [];
			const writer = new Writer(
				new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
				version,
			);
			for (const resp of resps) await encodeSubscribeResponse(writer, resp, version);
			for (const chunk of chunks) stream.inbound.enqueue(chunk);
			await drainReactions();
		};
		await send([{ start: answer(version, 0n) }, { drop: new SubscribeDrop({ start: 1n, end: 3n }) }]);
		if (!entry) throw new Error("no subscription");
		hooks.createEmpty(entry.track, 5n).finish();

		await send([
			{ skip: new SubscribeSkip({ start: 1n, end: 3n }) },
			// A later drop leaves the skip in place.
			{ drop: new SubscribeDrop({ start: 2n, end: 3n }) },
			// Group 5 arrived, so the skip names only 4 and 6.
			{ skip: new SubscribeSkip({ start: 4n, end: 7n }) },
		]);
		expect(() => hooks.createEmpty(entry?.track as Producer, 1n)).toThrow(Skipped);
		expect(() => hooks.createEmpty(entry?.track as Producer, 2n)).toThrow(Skipped);
		expect(entry.tail.covers(4n, 7n)).toBe(true);
		expect(warn).toHaveBeenCalledTimes(1);

		const reader = entry.track.subscribe(withMax({ delay: { max: null } }));
		const got: unknown[] = [];
		for (
			let next = hooks.tryRecvGroup(reader, true);
			next.kind !== "idle";
			next = hooks.tryRecvGroup(reader, true)
		) {
			if (next.kind === "group") got.push(next.group.start);
			else if (next.kind === "drop") got.push([next.start, next.end, next.reason === "skip"]);
			else break;
		}
		expect(got).toEqual([[1n, 3n, true], [4n, 5n, true], [6n, 7n, true], 5n]);
		reader.close();
	} finally {
		warn.mockRestore();
		responses.mockRestore();
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// SKIP is a Group Stream's verdict on its own group. A publisher resetting the whole SUBSCRIBE with
// it says nothing of the groups still arriving, which end as cut off rather than as never produced.
// Mirrors the Rust `a_subscribe_reset_with_skip_retracts_no_group`.
test.each([Version.DRAFT_05, Version.DRAFT_06, Version.DRAFT_07])(
	"a SUBSCRIBE reset with SKIP retracts no group at %p",
	async (version) => {
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		type Entry = { track: Producer };
		let entry: Entry | undefined;
		const internal = subscriber as unknown as {
			runResponses: (stream: unknown, entry: Entry) => Promise<void>;
		};
		const runResponses = internal.runResponses.bind(internal);
		const responses = spyOn(internal, "runResponses").mockImplementation((stream, captured) => {
			entry = captured;
			return runResponses(stream, captured);
		});
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const broadcast = subscriber.consume(Path.from("room"));
		const track = broadcast.track("video").subscribe();
		try {
			await opened(0);
			await answerTrackInfo(streams[0], version);
			const stream = await opened(1);
			await stream.reading;
			if (!entry) throw new Error("no subscription");
			const open = hooks.createEmpty(entry.track, 22n);

			stream.inbound.error(
				Object.assign(new Error("reset"), { source: "stream", streamErrorCode: StreamCode.Skip }),
			);
			expect(await open.closed).toMatchObject({ code: StreamCode.Internal });
		} finally {
			warn.mockRestore();
			responses.mockRestore();
			track.close();
			broadcast.close();
			subscriber.close();
		}
	},
);

// A live read and a bounded one share the upstream SUBSCRIBE, so its reset ends both, each with the
// publisher's own error rather than a clean or dropped end that would hide the refusal.
// Mirrors the Rust `a_subscribe_reset_ends_live_and_bounded_reads_with_its_error`.
test.each([StreamCode.Unauthorized, StreamCode.NotFound, StreamCode.Unroutable, StreamCode.MalformedTrack])(
	"a SUBSCRIBE reset with code %p ends live and bounded reads with it",
	async (code) => {
		const version = Version.DRAFT_07;
		const { quic, streams, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const broadcast = subscriber.consume(Path.from("room"));
		const bounded = { start: 0n, end: 0n };
		const readers = [[LATEST], [bounded], [LATEST, bounded]].map((ranges) =>
			broadcast.track("video").subscribe({ ranges }),
		);
		try {
			await opened(0);
			await answerTrackInfo(streams[0], version);
			const stream = await opened(1);
			const sent = new Reader(stream.outbound, undefined, version);
			expect(await sent.u53()).toBe(StreamId.Subscribe);
			const { ranges } = await Subscribe.decode(sent, version);
			expect(new Set(ranges?.map((range) => range.end === undefined))).toEqual(new Set([true, false]));
			await stream.reading;
			stream.inbound.error(Object.assign(new Error("reset"), { source: "stream", streamErrorCode: code }));
			for (const reader of readers) expect(await reader.closed).toMatchObject({ code });
		} finally {
			warn.mockRestore();
			for (const reader of readers) reader.close();
			broadcast.close();
			subscriber.close();
		}
	},
);

// A publisher skipping a group after its frame 0 reached the relay supersedes the relay's copy:
// the reader holding it reads the skip, the key is skipped for good, and nothing is warned. Only a
// skip naming a copy that finished the group contradicts it, which keeps the group and warns.
test("a skip supersedes an unfinished copy on lite-07, and warns only for a finished one", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	type Entry = { track: Producer };
	let entry: Entry | undefined;
	const internal = subscriber as unknown as {
		runResponses: (stream: unknown, entry: Entry) => Promise<void>;
	};
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((stream, captured) => {
		entry = captured;
		return runResponses(stream, captured);
	});
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe(withMax({ delay: { max: Duration.millis(500) } }));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const stream = await opened(1);
		await stream.reading;
		const send = async (resps: SubscribeResponse[]) => {
			const chunks: Uint8Array[] = [];
			const writer = new Writer(
				new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
				version,
			);
			for (const resp of resps) await encodeSubscribeResponse(writer, resp, version);
			for (const chunk of chunks) stream.inbound.enqueue(chunk);
			await drainReactions();
		};
		await send([{ start: answer(version, 0n) }]);
		if (!entry) throw new Error("no subscription");
		const copy = entry.track;

		// Frame 0 of group 0 reached the relay, and a reader took it.
		const open = hooks.createEmpty(copy, 0n);
		open.writeFrame({ payload: new Uint8Array([0]), timestamp: Timestamp.unscaled(0n) });
		const reader = copy.subscribe(withMax({ delay: { max: null } }));
		const held = await reader.recvGroup();
		expect(held?.start).toBe(0n);
		expect(await held?.readFrame()).toBeDefined();
		const pending = held?.readFrame().then(
			() => undefined,
			(err: unknown) => err,
		);

		await send([{ skip: new SubscribeSkip({ start: 0n, end: 1n }) }]);
		expect(await pending).toMatchObject({ code: StreamCode.Skip });
		expect(() => hooks.createEmpty(copy, 0n)).toThrow(Skipped);
		expect(warn).not.toHaveBeenCalled();

		// Group 1 finished on the relay, so a skip naming it keeps it and warns.
		const finished = hooks.createEmpty(copy, 1n);
		finished.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.unscaled(1n) });
		finished.finish();
		await send([{ skip: new SubscribeSkip({ start: 1n, end: 2n }) }]);
		expect(warn).toHaveBeenCalledTimes(1);
		const kept = await reader.recvGroup();
		expect(kept?.start).toBe(1n);
		expect(await kept?.readFrame()).toBeDefined();
		reader.close();
	} finally {
		warn.mockRestore();
		responses.mockRestore();
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A group stream reset before its header arrived reaches a relay only as a SUBSCRIBE_DROP. Such a
// drop is the subscription's alone: the copy records no not-found group, so a reader asks for the
// group again.
test("a lost-header drop on lite-07 records nothing, so a fill asks again", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	type Entry = { track: Producer };
	let entry: Entry | undefined;
	const internal = subscriber as unknown as {
		runResponses: (stream: unknown, entry: Entry) => Promise<void>;
	};
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((stream, captured) => {
		entry = captured;
		return runResponses(stream, captured);
	});
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe(withMax({ delay: { max: null } }));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const stream = await opened(1);
		await stream.reading;
		const send = async (resps: SubscribeResponse[]) => {
			const chunks: Uint8Array[] = [];
			const writer = new Writer(
				new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
				version,
			);
			for (const resp of resps) await encodeSubscribeResponse(writer, resp, version);
			for (const chunk of chunks) stream.inbound.enqueue(chunk);
			await drainReactions();
		};
		await send([{ start: answer(version, 0n) }]);
		if (!entry) throw new Error("no subscription");
		const copy = entry.track;
		const requests = copy.requests();
		const group = hooks.createEmpty(copy, 1n);
		group.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.unscaled(1n) });
		group.finish();

		await send([{ drop: new SubscribeDrop({ start: 0n, end: 1n }) }]);
		// No drop is held for the key, and a reader of it asks the fill handler.
		const reader = copy.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n }] }));
		const first = hooks.tryRecvGroup(reader, true);
		expect(first.kind === "group" && first.group.start).toBe(1n);
		expect(hooks.tryRecvGroup(reader, true)).toMatchObject({ kind: "idle" });
		const fill = await requests.requestedFill();
		expect(fill && [fill.start, fill.end]).toEqual([0n, 1n]);
		const again = fill?.accept(0n);
		again?.writeFrame({ payload: new Uint8Array([0]), timestamp: Timestamp.unscaled(0n) });
		again?.finish();
		fill?.close();
		expect((await reader.recvGroup())?.start).toBe(0n);
		reader.close();
		requests.close();
	} finally {
		responses.mockRestore();
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

test.each(["separate", "buffered"] as const)(
	"an unanswered time range keeps its floor across %s STARTs",
	async (mode) => {
		const version = Version.DRAFT_07;
		const { quic, opened } = fakeSession();
		const subscriber = new Subscriber(quic, version, toHop(1n));
		const starts = spyOn(hooks, "startTrack");
		const broadcast = subscriber.consume(Path.from("room"));
		const track = broadcast.track("video").subscribe({
			ranges: [{ start: 3000n, end: 4000n }, { start: 5000n, end: 6000n }, { start: 100_000n }],
		});
		try {
			await answerTrackInfo(await opened(0), version, 1000);
			const stream = await opened(1);
			const sent = new Reader(stream.outbound, undefined, version);
			expect(await sent.u53()).toBe(StreamId.Subscribe);
			const asked = await Subscribe.decode(sent, version);
			expect(asked.ranges?.[2]?.start).toEqual({ time: 100_000n });
			const replies = [
				{ start: answer(version, 3000n, 0n, { position: { group: 3000n, frame: 0 }, ended: false }) },
				{ start: answer(version, 5000n, 1n, { position: { group: 200_000n, frame: 0 }, ended: false }) },
			];
			if (mode === "buffered") {
				const chunks: Uint8Array[] = [];
				const writer = new Writer(
					new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
					version,
				);
				for (const reply of replies) await encodeSubscribeResponse(writer, reply, version);
				starts.mockClear();
				stream.inbound.enqueue(concat(chunks));
				await drainReactions();
				expect(starts.mock.calls.filter(([, state]) => state.start !== undefined)).toHaveLength(1);
			} else {
				await respond(stream, version, replies.slice(0, 1));
				await drainReactions();
				expect(starts.mock.calls.at(-1)?.[1].unplaced?.[0]?.start).toBe(3000n);
				await respond(stream, version, replies.slice(1));
			}
			await drainReactions();
			// Beside the answered ones, it feeds nothing, but the route still owes it.
			expect(starts.mock.calls.at(-1)?.[1].unplaced?.[0]?.start).toBe(3000n);
		} finally {
			starts.mockRestore();
			track.close();
			broadcast.close();
			subscriber.close();
		}
	},
);

test("an empty fill START leaves the same keys owed to the demand range", async () => {
	const version = Version.DRAFT_07;
	const { quic, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	type Entry = {
		live: LiveRanges;
		fillIds: Set<bigint>;
		tail: { covers(start: bigint, end: bigint): boolean };
	};
	let entry: Entry | undefined;
	const internal = subscriber as unknown as {
		runResponses: (stream: unknown, entry: Entry) => Promise<void>;
	};
	const runResponses = internal.runResponses.bind(internal);
	const responses = spyOn(internal, "runResponses").mockImplementation((stream, captured) => {
		entry = captured;
		return runResponses(stream, captured);
	});
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe({ ranges: [{}] });
	try {
		await answerTrackInfo(await opened(0), version, 1000);
		const stream = await opened(1);
		await stream.reading;
		if (!entry) throw new Error("no subscription");
		const { added } = entry.live.apply(
			new SubscribeUpdate({ priority: 0, ranges: [{ start: { absolute: 0n }, end: { absolute: 1n } }] }),
		);
		const [[fill]] = added;
		entry.fillIds.add(fill);
		await respond(stream, version, [{ start: answer(version, 0n) }, { start: answer(version, undefined, fill) }]);
		await drainReactions();
		expect(entry.tail.covers(0n, 1n)).toBe(false);
		await subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), await groupStream(0, version));
		expect(entry.tail.covers(0n, 1n)).toBe(true);
	} finally {
		responses.mockRestore();
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// Before lite-05 the publisher FINs the subscribe stream only once the track is over, so that FIN
// finishes the track once the tail settles, rather than releasing it for another route.
test.each(
	[Version.DRAFT_01, Version.DRAFT_02, Version.DRAFT_03, Version.DRAFT_04].map((v) => [versionName(v), v] as const),
)("a %s publisher FIN finishes the track", async (_, version) => {
	const clock = manual();
	const { quic, streams, opened, closes } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	try {
		const stream = await opened(0);
		await stream.reading;
		const chunks: Uint8Array[] = [];
		const writer = new Writer(
			new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
			version,
		);
		await encodeSubscribeResponse(writer, { ok: new SubscribeOk({}) }, version);
		for (const chunk of chunks) streams[0].inbound.enqueue(chunk);
		streams[0].inbound.close();
		await drainReactions();

		await clock.advance(GRACE);
		expect(await track.finished()).toEqual({ group: 0n, frame: 0 });
		expect(await track.closed).toBeNull();
		expect(closes).toEqual([]);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A relay serving this copy onward over lite-07 answers a range following the live edge only once
// the copy knows where the edge is. Before lite-07 no answer says so, SUBSCRIBE_OK nor
// SUBSCRIBE_START: the copy's first live group does. Mirrors the Rust `Producer::edge_from_groups`.
test.each(
	[Version.DRAFT_01, Version.DRAFT_02, Version.DRAFT_03, Version.DRAFT_04, Version.DRAFT_05, Version.DRAFT_06].map(
		(v) => [versionName(v), v] as const,
	),
)("a %s copy learns where the live feed is from its first group", async (_, version) => {
	const { quic, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	const legacy = !hasTrackStream(version);
	try {
		if (!legacy) await answerTrackInfo(await opened(0), version);
		const stream = await opened(legacy ? 0 : 1);
		await stream.reading;
		await respond(stream, version, [legacy ? { ok: new SubscribeOk({}) } : { start: answer(version, 0n) }]);
		await drainReactions();
		expect(hooks.knowsEdge(track)).toBe(false);

		const group = new ReadableStream<Uint8Array>({
			start: (controller) => controller.enqueue(new Uint8Array([1, 0])),
		});
		void subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), new Reader(group, undefined, version));
		await drainReactions();
		expect(hooks.knowsEdge(track)).toBe(true);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// Before lite-05 a publisher may reset a group's stream and serve the group again. The new stream
// can land before the reset does, so it waits for the first and takes over. Mirrors the Rust
// `a_group_served_again_on_lite_04_takes_over`.
test.each(
	[Version.DRAFT_01, Version.DRAFT_02, Version.DRAFT_03, Version.DRAFT_04].map((v) => [versionName(v), v] as const),
)("a group served again on %s takes over", async (_, version) => {
	const { quic, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	try {
		const stream = await opened(0);
		await stream.reading;
		await respond(stream, version, [{ ok: new SubscribeOk({}) }]);
		const first = handStream(version);
		const again = handStream(version);
		void subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), first.reader);
		await drainReactions();
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), again.reader);
		again.write(new Uint8Array([1, 7]));
		again.finish();
		await drainReactions();
		expect(again.stopped()).toBeUndefined();
		first.reset(StreamCode.Cancel);
		await running;
		const group = await track.recvGroup();
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([7]));
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A session that dies once the publisher ended the track, but before the tail settled, cuts it
// off: the track ends with the session's error unless the declared end settled first. That end
// is SUBSCRIBE_END on lite-05+, and the FIN before it.
test.each([
	["lite-03 ends clean with its last group finished", Version.DRAFT_03, true],
	["lite-03 aborts with its last group still open", Version.DRAFT_03, false],
	["lite-05 ends clean with its last group finished", Version.DRAFT_05, true],
	["lite-05 aborts with its last group still owed", Version.DRAFT_05, false],
] as const)("a session death before the tail settles: %s", async (_, version, settled) => {
	const { quic, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	const died = new Error("session died");
	// Lite-05 asks for TRACK_INFO first; untimed, a frame is its size and payload.
	const legacy = version === Version.DRAFT_03;
	const frame = (controller: ReadableStreamDefaultController<Uint8Array>) =>
		controller.enqueue(new Uint8Array([1, 0]));
	try {
		if (!legacy) await answerTrackInfo(await opened(0), version);
		const subscribe = await opened(legacy ? 0 : 1);
		await subscribe.reading;
		const responses: SubscribeResponse[] = legacy
			? [{ ok: new SubscribeOk({}) }]
			: [{ start: answer(version, 0n) }, { end: new SubscribeEnd(1n) }];
		await respond(subscribe, version, responses, true);
		if (settled) {
			const group = new ReadableStream<Uint8Array>({
				start: (controller) => {
					frame(controller);
					controller.close();
				},
			});
			await subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), new Reader(group, undefined, version));
		} else if (legacy) {
			// Lite-03 says nothing about which groups are owed, so only a stream still being read is.
			const group = new ReadableStream<Uint8Array>({ start: frame });
			void subscriber.runGroup(new Group({ subscribe: 0n, key: 0n }), new Reader(group, undefined, version));
		}
		await drainReactions();

		subscriber.close(died);
		expect(await track.closed).toBe(settled ? null : died);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A publisher that finishes the track stops reading its subscribe stream, so a SUBSCRIBE_UPDATE
// written then fails. The track still ends with the publisher's finish; a reset still fails it.
test.each([
	["lite-05 finish", Version.DRAFT_05, "finish"],
	["lite-06 finish", Version.DRAFT_06, "finish"],
	["lite-07 finish", Version.DRAFT_07, "finish"],
	["lite-07 reset", Version.DRAFT_07, "reset"],
] as const)("an update the publisher stopped reading defers to its %s", async (_, version, end) => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const stream = await opened(1);
		await stream.reading;

		const stopped = Object.assign(new Error("The stream was aborted by the remote server"), {
			source: "stream",
			streamErrorCode: StreamCode.Cancel,
		});
		const refused = stream.stop(stopped);
		track.update(everyRange({}, { priority: 1 }));
		await refused;
		await drainReactions();
		expect(track.closed.peek()).toBeUndefined();

		if (end === "finish") {
			const chunks: Uint8Array[] = [];
			const writer = new Writer(
				new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
				version,
			);
			await encodeSubscribeResponse(writer, { end: new SubscribeEnd(0n) }, version);
			for (const chunk of chunks) stream.inbound.enqueue(chunk);
			stream.inbound.close();
			expect(await track.closed).toBeNull();
		} else {
			stream.inbound.error(
				Object.assign(new Error("reset"), { source: "stream", streamErrorCode: StreamCode.NotFound }),
			);
			const err = await track.closed;
			expect(err).toBeInstanceOf(StreamError);
			expect((err as StreamError).code).toBe(StreamCode.NotFound);
		}
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

// A lite-07 SUBSCRIBE_DROP whose Group End is not past its Group Start is a protocol violation.
test("a lite-07 drop with an empty span closes the session", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened, closes } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const stream = await opened(1);
		await stream.reading;
		const chunks: Uint8Array[] = [];
		const writer = new Writer(
			new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
			version,
		);
		await encodeSubscribeResponse(writer, { start: answer(version, 0n) }, version);
		for (const chunk of chunks) stream.inbound.enqueue(chunk);
		// Type, length, Group Start 4, Group End 4, OLD.
		stream.inbound.enqueue(new Uint8Array([2, 3, 4, 4, StreamCode.Old]));
		expect(await track.closed).toBeInstanceOf(ProtocolViolation);
		await drainReactions();
		expect(closes.map((info) => info?.closeCode)).toEqual([SessionCode.ProtocolViolation]);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

test("an unknown subscribe response type closes the session", async () => {
	const { quic, streams, opened, closes } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	try {
		await opened(0);
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		await (await opened(1)).reading;
		// An unassigned response type is a session protocol violation.
		streams[1].inbound.enqueue(new Uint8Array([6, 0]));
		expect(await track.closed).toBeInstanceOf(ProtocolViolation);
		await drainReactions();
		expect(closes.map((info) => info?.closeCode)).toEqual([SessionCode.ProtocolViolation]);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

test("closing a broadcast while TRACK_INFO is pending leaves no unhandled rejection", async () => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const unhandled: unknown[] = [];
	const onUnhandled = (reason: unknown) => unhandled.push(reason);
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	process.on("unhandledRejection", onUnhandled);
	try {
		await opened(0);
		await streams[0].reading;
		broadcast.close();
		track.close();
		await streams[0].aborted;
		await streams[1].aborted;
		await drainReactions();
		expect(streams).toHaveLength(2);
		expect(unhandled).toEqual([]);
	} finally {
		process.off("unhandledRejection", onUnhandled);
		subscriber.close();
	}
});

const announceStart = (suffix: string) => (w: Writer) =>
	encodeAnnounceBroadcast(w, { status: "active", suffix: Path.from(suffix), hops: [PUBLISHER_A] }, Version.DRAFT_06);

test("a counted initial set syncs once the reader is past its last announce", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceOk(PEER, 2).encode(w, Version.DRAFT_06));
	await send(announceStart("a"));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("a"), kind: "start" });
	expect(announced.synced.peek()).toBe(false);

	await send(announceStart("b"));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("b"), kind: "start" });
	await settle();
	// Still handling the last of them.
	expect(announced.synced.peek()).toBe(false);

	void announced.next();
	await settle();
	expect(announced.synced.peek()).toBe(true);

	announced.close();
	subscriber.close();
});

test("an empty initial set syncs on the answer", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_06);
	const announced = subscriber.wireRoutes();
	await settle();
	expect(announced.synced.peek()).toBe(false);

	await send((w) => new AnnounceOk(PEER, 0).encode(w, Version.DRAFT_06));
	await settle();
	expect(announced.synced.peek()).toBe(true);

	announced.close();
	subscriber.close();
});

test("a counted initial set cut short is a protocol violation", async () => {
	for (const cut of ["ended", "fin"] as const) {
		const { subscriber, send, finish, sessionEnded, settle } = announceHarness(Version.DRAFT_06);
		const announced = subscriber.wireRoutes();
		await settle();

		await send((w) => new AnnounceOk(PEER, 2).encode(w, Version.DRAFT_06));
		await send(announceStart("a"));
		if (cut === "ended") {
			await send((w) => encodeAnnounceBroadcast(w, { status: "endedId", id: 0n }, Version.DRAFT_06));
		} else {
			finish();
		}

		expect(await announced.next()).toMatchObject({ prefix: Path.from("a"), kind: "start" });
		await expect(announced.next()).rejects.toThrow("inside the initial set");
		expect((await sessionEnded())?.closeCode).toBe(SessionCode.ProtocolViolation);
		subscriber.close();
	}
});

test.each([Version.DRAFT_03, Version.DRAFT_04])(
	"a version without a boundary syncs once the request is out on %s",
	async (version) => {
		const yielding = spyOn(Budget.prototype, "poll").mockImplementation(() => yieldNow());
		const { subscriber, settle } = announceHarness(version);
		const announced = subscriber.wireRoutes();
		try {
			expect(announced.synced.peek()).toBe(false);
			await settle();
			expect(announced.synced.peek()).toBe(true);
		} finally {
			announced.close();
			subscriber.close();
			yielding.mockRestore();
		}
	},
);

test("announce init is the initial set", async () => {
	const { subscriber, send, settle } = announceHarness(Version.DRAFT_02);
	const announced = subscriber.wireRoutes();
	await settle();

	await send((w) => new AnnounceInit([Path.from("room")]).encode(w, Version.DRAFT_02));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "start" });
	void announced.next();
	await settle();
	expect(announced.synced.peek()).toBe(true);

	announced.close();
	subscriber.close();
});

// A FETCH waits for its answer, or a slot a transport queued it for, until its caller leaves.
test.each(["answer", "credit"] as const)("FETCH waiting for %s ends with its caller", async (stage) => {
	const clock = manual();
	const { quic, streams, opened } = fakeSession(stage === "credit" ? [1] : []);
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	const cancel = new AbortController();
	let failure: unknown;
	const fetch = subscriber
		.fetchGroup(Path.from("room"), "video", 0n, { signal: cancel.signal })
		.catch((err: unknown) => {
			failure = err;
		});
	try {
		await opened(0);
		await streams[0].reading;
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		await opened(1);
		if (stage === "answer") await streams[1].reading;
		await clock.advance(Duration.millis(3_600_000));
		expect(failure).toBeUndefined();
		const reason = new Error("left");
		cancel.abort(reason);
		await fetch;
		expect(failure).toBe(reason);
		// Credit granted once the caller has left can't send the FETCH.
		await clock.advance(Duration.ZERO);
		if (stage === "credit") streams[1].release();
		if (stage === "credit") {
			await drainReactions();
			expect(streams[1].written).toEqual([]);
		} else {
			// On lite-07, one-shot SUBSCRIBE + immediate FIN already closed the write half,
			// so cancellation sends STOP_SENDING on the read half.
			await streams[1].cancelled;
		}
	} finally {
		subscriber.close();
	}
});

/**
 * A PROBE stream to a peer whose SETUP advertised `level`: `sent` reads back what the
 * subscriber wrote, and `finish` plays the peer's FIN.
 */
function probeTargetHarness(level: ProbeLevel, options?: { failTarget?: boolean; stallTarget?: boolean }) {
	const version = Version.DRAFT_06;
	let written!: ReadableStreamDefaultController<Uint8Array>;
	const sent = new Reader(
		new ReadableStream<Uint8Array>({ start: (controller) => (written = controller) }),
		undefined,
		version,
	);
	let inbound!: ReadableStreamDefaultController<Uint8Array>;
	let writes = 0;
	let stall!: () => void;
	const stalled = new Promise<void>((resolve) => (stall = resolve));
	let release!: () => void;
	const released = new Promise<void>((resolve) => (release = resolve));
	let reset!: (reason: unknown) => void;
	const aborted = new Promise<unknown>((resolve) => (reset = resolve));
	const quic = fakeTransport({
		createBidirectionalStream: async () => ({
			readable: new ReadableStream<Uint8Array>({ start: (controller) => (inbound = controller) }),
			writable: new WritableStream<Uint8Array>({
				write: async (chunk, controller) => {
					// Only the stream type precedes the first target.
					if (writes++ > 0) {
						if (options?.failTarget) throw new Error("write failed");
						// A peer that stops draining the stream at the first target: only `release`
						// or a reset ends that write.
						if (options?.stallTarget && writes === 2) {
							stall();
							await new Promise<void>((resolve, reject) => {
								void released.then(resolve);
								controller.signal.addEventListener("abort", () => {
									reset(controller.signal.reason);
									reject(controller.signal.reason);
								});
							});
						}
					}
					written.enqueue(new Uint8Array(chunk));
				},
				close: () => written.close(),
			}),
		}),
	});
	const peerSetup = new Signal<Setup | undefined>(new Setup({ probe: level }));
	const subscriber = new Subscriber(quic, version, toHop(1n), new Signal<ProbeStats>({}), peerSetup);
	return {
		subscriber,
		sent,
		version,
		stalled,
		release,
		aborted,
		finish: () => inbound.close(),
	};
}

// The viewers' sum reaches the peer as its PROBE target: only once nonzero, on every change,
// and retracted with a zero, while an opt-out sends nothing at all.
test("the PROBE stream sends the viewers' target to an Increase peer", async () => {
	const clock = manual();
	const { subscriber, sent, version, finish } = probeTargetHarness(ProbeLevel.Increase);
	const viewers = new Viewers();
	viewers.setTarget(0);
	const running = subscriber.runProbe(undefined, viewers.target);
	expect(await sent.u53()).toBe(StreamId.Probe);

	// Opted out: a viewer moves nothing onto the wire until the override clears.
	const first = viewers.watch(1_000_000);
	viewers.setTarget(undefined);
	expect((await Probe.decode(sent, version)).bitrate).toBe(1_000_000);

	const second = viewers.watch(2_000_000);
	expect((await Probe.decode(sent, version)).bitrate).toBe(3_000_000);

	first.close();
	expect((await Probe.decode(sent, version)).bitrate).toBe(2_000_000);

	// Dropping to zero retracts the target as unknown on the wire.
	second.close();
	expect((await Probe.decode(sent, version)).bitrate).toBeUndefined();

	// Reading the target back only proves its bytes were written: the writer may still be
	// yielding its write budget, and a FIN then would reset the stream instead of closing it.
	await clock.advance(Duration.ZERO);
	finish();
	await running;
	expect(await sent.done()).toBe(true);
	subscriber.close();
	viewers.close();
});

// The writer and reader are independent: a failed target write ends the probe even while
// the peer keeps its side open.
test("a failed PROBE target write ends the probe", async () => {
	const { subscriber, sent } = probeTargetHarness(ProbeLevel.Increase, { failTarget: true });
	const viewers = new Viewers();
	const viewer = viewers.watch(1_000_000);
	const running = subscriber.runProbe(undefined, viewers.target);
	expect(await sent.u53()).toBe(StreamId.Probe);

	await running;
	viewer.close();
	subscriber.close();
	viewers.close();
});

// Ending the probe resets a stream whose target write the peer never drained, rather than
// queueing a close behind that write and holding the stream open.
test("ending the probe resets a stalled PROBE target write", async () => {
	const { subscriber, sent, stalled, aborted } = probeTargetHarness(ProbeLevel.Increase, { stallTarget: true });
	const viewers = new Viewers();
	const viewer = viewers.watch(1_000_000);
	const stop = new AbortController();
	const running = subscriber.runProbe(stop.signal, viewers.target);
	expect(await sent.u53()).toBe(StreamId.Probe);
	await stalled;

	stop.abort();
	await running;
	expect(await aborted).toBeDefined();
	viewer.close();
	subscriber.close();
	viewers.close();
});

// A peer that stops reading holds one target: the changes made meanwhile queue nothing
// behind it, and only the latest is sent once the write drains.
test("a stalled PROBE writer sends only the latest target once it drains", async () => {
	const clock = manual();
	const { subscriber, sent, version, stalled, release, finish } = probeTargetHarness(ProbeLevel.Increase, {
		stallTarget: true,
	});
	const viewers = new Viewers();
	const viewer = viewers.watch(1_000_000);
	const running = subscriber.runProbe(undefined, viewers.target);
	expect(await sent.u53()).toBe(StreamId.Probe);
	await stalled;

	for (const rate of [2_000_000, 3_000_000, 4_000_000]) {
		viewer.update(rate);
		await drainReactions();
	}
	release();
	expect((await Probe.decode(sent, version)).bitrate).toBe(1_000_000);
	expect((await Probe.decode(sent, version)).bitrate).toBe(4_000_000);

	// Let the last write finish yielding before the FIN, as in the test above.
	await clock.advance(Duration.ZERO);
	finish();
	await running;
	expect(await sent.done()).toBe(true);
	viewer.close();
	subscriber.close();
	viewers.close();
});

// A Report-level peer only measures, so it is never sent a target to ignore.
test("the PROBE stream sends no target to a Report peer", async () => {
	const { subscriber, sent, finish } = probeTargetHarness(ProbeLevel.Report);
	const viewers = new Viewers();
	const viewer = viewers.watch(1_000_000);
	const running = subscriber.runProbe(undefined, viewers.target);
	expect(await sent.u53()).toBe(StreamId.Probe);

	finish();
	await running;
	expect(await sent.done()).toBe(true);
	viewer.close();
	subscriber.close();
	viewers.close();
});

// Announce streams overlapping at a path share the identity minted for it, but a replacement
// delivered on both, interleaved, is a new stream on each: holder counts alone would hand it
// the old identity, splicing the two.
test("an interleaved replacement mints a fresh identity", () => {
	const minted = new Minted();
	const path = Path.from("room/host");
	const old = minted.acquire(path);
	expect(Identity.isMinted(old)).toBe(true);
	expect(minted.acquire(path)).toBe(old);

	// END1, START1, END2, START2.
	minted.release(path, old, true);
	const replacement = minted.acquire(path);
	expect(replacement).not.toBe(old);
	minted.release(path, old, true);
	expect(minted.acquire(path)).toBe(replacement);

	// A stream closing ends nothing: the other's advertisement keeps its identity.
	minted.release(path, replacement, false);
	expect(minted.acquire(path)).toBe(replacement);
});

// Reader demand applies inside a frame too, including when its peer never sends another byte.
test("a fetch stops a stalled frame only after its last coalesced reader leaves", async () => {
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
	try {
		const a = subscriber.fetchGroup(Path.from("room"), "video", 0n);
		const b = subscriber.fetchGroup(Path.from("room"), "video", 0n);
		await opened(0);
		await answerTrackInfo(streams[0], Version.DRAFT_07);
		await opened(1);
		await streams[1].reading;
		const delivered = await deliver(subscriber, streams[1]);
		await delivered.frame(new Uint8Array(SEGMENT_BYTES * 2), 0);
		const first = await a;
		const last = await b;
		const firstFrame = await first.nextFrame();
		const lastFrame = await last.nextFrame();
		if (!firstFrame || !lastFrame) throw new Error("missing frame header");
		first.close();
		delivered.write(Uint8Array.of(7));
		expect(await lastFrame.readChunk()).toEqual(Uint8Array.of(7));
		last.close();
		expect(((await delivered.stopped) as StreamError).code).toBe(StreamCode.Cancel);
	} finally {
		subscriber.close();
	}
});

test("a cancelled legacy datagram lookup cannot refuse a stream answer arriving before auth settles", async () => {
	const { quic, streams, opened } = fakeSession();
	Object.defineProperty(quic, "datagrams", {
		value: { maxDatagramSize: 1200, readable: new ReadableStream<Uint8Array>() },
	});
	const waiting = Promise.withResolvers<void>();
	const release = Promise.withResolvers<void>();
	let calls = 0;
	const auth = {
		async ready() {
			if (++calls === 2) {
				waiting.resolve();
				await release.promise;
			}
			return true;
		},
	} as unknown as AuthSession;
	const version = Version.DRAFT_06;
	const subscriber = new Subscriber(
		quic,
		version,
		toHop(1n),
		undefined,
		undefined,
		undefined,
		undefined,
		undefined,
		auth,
	);
	const remote = subscriber.consume(Path.from("room"));
	const grouped = remote.track("video").subscribe();
	let datagrams: ReturnType<typeof remote.datagrams> | undefined;
	try {
		await opened(1);
		datagrams = remote.datagrams("video");
		await waiting.promise;
		const info = datagrams.info();
		datagrams.close();
		await expect(info).rejects.toBeInstanceOf(StreamError);
		await answerTrackInfo(streams[0], version);
		await grouped.info();
		const writer = new Writer(
			new WritableStream<Uint8Array>({ write: (chunk) => streams[1].inbound.enqueue(new Uint8Array(chunk)) }),
			version,
		);
		await encodeSubscribeResponse(writer, { start: answer(version, 0n) }, version);
		await encodeSubscribeResponse(writer, { end: new SubscribeEnd(0n) }, version);
		streams[1].inbound.close();
		expect(await grouped.recvGroup()).toBeUndefined();
	} finally {
		release.resolve();
		datagrams?.close();
		grouped.close();
		remote.close();
		subscriber.close();
	}
});

// A lite-07 session whose peer the test plays: what the peer sends on its Announce Stream reaches
// the subscriber in order, as the session delivers it, and each edit the subscriber sends on its
// own is answered at once. `another` adds a reader, which shares the stream.
async function routedStream(options?: RouteOptions, scope?: Path.Valid) {
	const version = Version.DRAFT_07;
	const { quic, opened, closes } = fakeSession();
	let sent!: ReadableStreamDefaultController<Uint8Array>;
	const outbound = new ReadableStream<Uint8Array>({ start: (controller) => (sent = controller) });
	Object.assign(quic, {
		createUnidirectionalStream: async () =>
			new WritableStream<Uint8Array>({
				write: (chunk) => sent.enqueue(new Uint8Array(chunk)),
				close: () => sent.close(),
			}),
	});
	const subscriber = new Subscriber(quic, version, toHop(1n));

	// One message at a time, in the order the peer wrote them. A violation ends the session, as
	// the connection does for one on the peer's Announce Stream.
	let delivering = Promise.resolve();
	const deliver = (bytes: Uint8Array | Promise<Uint8Array>) => {
		const done = delivering.then(async () => {
			try {
				const msg = await decodeAnnounceBroadcast(new Reader(undefined, await bytes, version), version);
				await subscriber.announce(msg);
			} catch (err) {
				const violation = closeViolation(quic, err);
				if (!violation) throw err;
				subscriber.close(violation);
			}
		});
		delivering = done.catch(() => {});
		return done;
	};
	const send = (msg: AnnounceBroadcast) =>
		deliver(Writer.collect(version, (w) => encodeAnnounceBroadcast(w, msg, version)));
	// Bytes as a newer or broken peer might write them.
	const raw = (bytes: number[]) => deliver(new Uint8Array(bytes));

	// The edits the subscriber sent, each answered with an ANNOUNCE_OK as it arrives.
	const edits: { remove: bigint[]; add: Add[] }[] = [];
	const replies = new Reader(outbound, undefined, version);
	void (async () => {
		expect(await replies.u53()).toBe(DataType.Announce);
		for (;;) {
			const msg = await decodeAnnounceBroadcastMaybe(replies, version);
			if (!msg) break;
			if (msg.status !== "request") throw new Error(`the subscriber sent ${msg.status}`);
			edits.push({ remove: msg.remove, add: msg.add });
			void send({ status: "ok" });
		}
	})();
	// Everything the subscriber had to send is out, and the peer's answers to it are in.
	const settled = async () => {
		for (let i = 0; i < 8; i++) await yieldNow();
		await delivering;
	};

	const another = async (scope?: Path.Valid, more?: RouteOptions) => {
		const announced = subscriber.wireRoutes(scope, more ?? options);
		await settled();
		return { announced };
	};
	const announced = subscriber.wireRoutes(scope, options);
	while (edits.length === 0) await yieldNow();
	await settled();
	// The TRACK request a consume of `path` opens as the session's `index`th bidirectional stream.
	const trackRequest = async (path: Path.Valid, index: number, pin?: Identity.Valid) => {
		const consumed = subscriber.consume(path, pin);
		const info = consumed
			.track("video")
			.info()
			.catch(() => {});
		const opening = await opened(index);
		const reader = new Reader(opening.outbound, undefined, version);
		expect(await reader.u53()).toBe(StreamId.Track);
		const request = await Track.decode(reader, version);
		return { request, consumed, info };
	};
	return { subscriber, announced, send, raw, edits, settled, closes, version, trackRequest, another, opened };
}

const claimOf = (extra: Partial<Claim> = {}): Claim => ({ ...ownClaim(0n), ...extra });

// A claim starts, changes, and ends by its Announce ID, and its path is free once it ends.
test("a lite-07 claim at the root updates and ends", async () => {
	const { subscriber, announced, send } = await routedStream();
	const root = Path.empty();
	const i = Identity.parse("i");

	await send({ status: "start", suffix: root, identity: i, claim: claimOf() });
	// Priced past this session's link.
	expect(await announced.next()).toMatchObject({ prefix: root, kind: "start", route: { identity: i, cost: 1n } });

	await send({ status: "change", id: 0n, claim: claimOf({ cost: 4n }) });
	expect(await announced.next()).toMatchObject({ prefix: root, kind: "update", route: { cost: 5n } });

	// Another epoch of the identity restarts what was read through it.
	await send({ status: "change", id: 0n, claim: claimOf({ epoch: 1n, cost: 4n }) });
	expect(await announced.next()).toMatchObject({ prefix: root, kind: "restart", route: { epoch: 1n } });

	await send({ status: "endedId", id: 0n, lost: false });
	expect(await announced.next()).toMatchObject({ prefix: root, kind: "end" });

	// Its path is free again, so starting it anew is no duplicate.
	await send({ status: "start", suffix: root, identity: i, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: root, kind: "start" });

	announced.close();
	subscriber.close();
});

// Losing a route or its stream leaves the publisher's claim offline.
test.each(["lost route", "stream FIN"] as const)("a lite-07 claim goes offline after %s", async (cause) => {
	const { subscriber, announced, send } = await routedStream();
	const room = Path.from("room");
	await send({ status: "start", suffix: room, identity: Identity.parse("i"), claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "start" });
	if (cause === "lost route") await send({ status: "endedId", id: 0n, lost: true });
	else subscriber.announceFinished();
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "offline" });
	announced.close();
	subscriber.close();
});

test("a looped lite-07 claim stays out of the ranking until its chain clears", async () => {
	const { subscriber, announced, send } = await routedStream();
	const room = Path.from("room");
	const looped = claimOf({ chain: [7n, 8n, 7n] });
	const good = Identity.parse("good");
	const bad = Identity.parse("bad");
	await send({ status: "start", suffix: room, identity: bad, claim: looped });
	await send({ status: "start", suffix: room, identity: good, claim: claimOf({ cost: 1n }) });
	expect(await announced.next()).toMatchObject({ route: { identity: good } });
	await send({ status: "change", id: 0n, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ route: { identity: bad } });
	await send({ status: "change", id: 0n, claim: looped });
	expect(await announced.next()).toMatchObject({ route: { identity: good } });
	announced.close();
	subscriber.close();
});

// The unavailable bit counts only on a run this node already holds: a claim first told
// unavailable is not there, and one it held turns unavailable and stays.
test("a lite-07 claim is taken once it is told available, and held while unavailable", async () => {
	const { subscriber, announced, send, settled } = await routedStream();
	const [held, late] = [Path.from("held"), Path.from("late")];
	const i = Identity.parse("i");

	await send({ status: "start", suffix: late, identity: i, claim: claimOf({ unavailable: true }) });
	await send({ status: "start", suffix: held, identity: i, claim: claimOf() });
	// Nothing can serve the claim told unavailable first, so only the other shows.
	expect(await announced.next()).toMatchObject({ prefix: held, kind: "start", route: { available: true } });

	await send({ status: "change", id: 1n, claim: claimOf({ unavailable: true }) });
	expect(await announced.next()).toMatchObject({ prefix: held, kind: "update", route: { available: false } });
	await send({ status: "change", id: 1n, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: held, kind: "update", route: { available: true } });

	await send({ status: "change", id: 0n, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: late, kind: "start", route: { available: true } });

	// Another run told unavailable is not taken, and the one held before it is lost.
	await send({ status: "change", id: 0n, claim: claimOf({ epoch: 1n, unavailable: true }) });
	expect(await announced.next()).toMatchObject({ prefix: late, kind: "offline" });
	// Ending a claim that was never taken reports nothing.
	await send({ status: "endedId", id: 0n, lost: true });
	await send({ status: "endedId", id: 1n, lost: false });
	await settled();
	expect(await announced.next()).toMatchObject({ prefix: held, kind: "end" });

	announced.close();
	subscriber.close();
});

// The peer sends each identity's claim at a path, and the reader is shown the best: the cheaper
// one, then the other once it ends.
test("a lite-07 path claimed by two identities fails over when the cheaper one ends", async () => {
	const { subscriber, announced, send, trackRequest } = await routedStream();
	const room = Path.from("room");
	const [a, b] = [Identity.parse("a"), Identity.parse("b")];

	await send({ status: "start", suffix: room, identity: a, claim: claimOf({ cost: 5n }) });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "start", route: { identity: a } });
	await send({ status: "start", suffix: room, identity: b, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "restart", route: { identity: b } });
	const first = await trackRequest(room, 0);
	expect(first.request).toMatchObject({ identity: b });

	await send({ status: "endedId", id: 1n, lost: true });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "restart", route: { identity: a } });
	const second = await trackRequest(room, 1);
	expect(second.request).toMatchObject({ identity: a });

	first.consumed.close();
	second.consumed.close();
	announced.close();
	subscriber.close();
	await Promise.all([first.info, second.info]);
});

// A full tie goes to the newest claim, and a re-price keeps a claim's place.
test("a lite-07 tie at a claim's path goes to the newest claim, a re-price keeping its place", async () => {
	const { subscriber, announced, send, trackRequest } = await routedStream();
	const room = Path.from("room");
	const other = Path.from("other");
	const [a, b] = [Identity.parse("a"), Identity.parse("b")];

	await send({ status: "start", suffix: room, identity: a, claim: claimOf({ cost: 4n }) });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "start", route: { identity: a } });
	await send({ status: "start", suffix: room, identity: b, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "restart", route: { identity: b } });

	// The older claim re-prices into a tie: the newer keeps the path, so nothing is reported.
	await send({ status: "change", id: 0n, claim: claimOf() });
	await send({ status: "start", suffix: other, identity: b, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: other, kind: "start" });
	const kept = await trackRequest(room, 0);
	expect(kept.request).toMatchObject({ identity: b });

	// Another epoch at the tie is the newest claim: both pick it.
	await send({ status: "change", id: 0n, claim: claimOf({ epoch: 1n }) });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "restart", route: { identity: a, epoch: 1n } });
	const restarted = await trackRequest(room, 1);
	expect(restarted.request).toMatchObject({ identity: a });

	kept.consumed.close();
	restarted.consumed.close();
	announced.close();
	subscriber.close();
	await Promise.all([kept.info, restarted.info]);
});

test("a lite-07 stream reports each identity's claim with claims", async () => {
	const { subscriber, announced, send } = await routedStream({ claims: true });
	const pool = Path.from("pool");
	const [a, b] = [Identity.parse("a"), Identity.parse("b")];
	await send({ status: "start", suffix: pool, identity: a, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: pool, kind: "start", route: { identity: a } });
	await send({ status: "start", suffix: pool, identity: b, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: pool, kind: "start", route: { identity: b } });

	// One ending takes only its own claim.
	await send({ status: "endedId", id: 0n, lost: true });
	expect(await announced.next()).toMatchObject({ prefix: pool, kind: "offline", route: { identity: a } });
	await send({ status: "change", id: 1n, claim: claimOf({ cost: 3n }) });
	expect(await announced.next()).toMatchObject({ prefix: pool, kind: "update", route: { identity: b, cost: 4n } });

	announced.close();
	subscriber.close();
});

// An identity's newer epoch made at `x` supersedes its older one filed at `x/a` a segment above it,
// so a reader of each identity's claim at `x/a` shows the epoch a consume pinned to it takes.
test("a lite-07 reader of each identity's claim drops an epoch superseded across filings", async () => {
	const { subscriber, announced, send, settled, another, trackRequest } = await routedStream();
	const [x, xa] = [Path.from("x"), Path.from("x/a")];
	const narrow = await another(xa, { claims: true });
	const i = Identity.parse("i");
	await send({ status: "start", suffix: xa, identity: i, claim: claimOf({ above: 1n, epoch: 1n }) });
	await send({ status: "start", suffix: x, identity: i, claim: claimOf({ epoch: 2n }) });
	await settled();
	let shown: bigint | undefined;
	for (;;) {
		const next = await Promise.race([narrow.announced.next(), settled().then(() => undefined)]);
		if (!next) break;
		shown = next.route.epoch;
	}
	const consumed = await trackRequest(xa, 0);
	expect(consumed.request).toMatchObject({ identity: i });
	expect(shown).toBe(2n);

	consumed.consumed.close();
	narrow.announced.close();
	announced.close();
	subscriber.close();
	await consumed.info;
});

test("a lite-07 reader below the request ranks a broader claim as above its prefix", async () => {
	const { subscriber, announced, send, edits, settled, another } = await routedStream();
	const [x, xa] = [Path.from("x"), Path.from("x/a")];
	const narrow = await another(xa);
	// The root covers the narrow reader, so its request is the root's alone.
	expect(edits).toHaveLength(1);
	const [broad, exact] = [Identity.parse("broad"), Identity.parse("exact")];
	await send({ status: "start", suffix: x, identity: broad, claim: claimOf() });
	// The broader claim shows first, one segment above the reader's prefix, until the exact one
	// arrives, which outranks it whatever it costs.
	expect(await narrow.announced.next()).toMatchObject({
		prefix: xa,
		kind: "start",
		route: { identity: broad, above: 1n },
	});
	await send({ status: "start", suffix: xa, identity: exact, claim: claimOf({ cost: 10n }) });
	await settled();
	expect(await narrow.announced.next()).toMatchObject({ prefix: xa, route: { identity: exact, above: 0n } });

	narrow.announced.close();
	announced.close();
	subscriber.close();
});

// Claims of one prefix, one made at `x` and one filed at `x/a` a segment above it, tie on every
// rank: a reader at `x/a` shows the claim a consume of `x/a` takes, the one filed at the path.
test("a lite-07 reader below the request shows the claim a consume of its prefix takes", async () => {
	const { subscriber, announced, send, settled, another, trackRequest } = await routedStream();
	const [x, xa] = [Path.from("x"), Path.from("x/a")];
	const narrow = await another(xa);
	const [made, filed] = [Identity.parse("made"), Identity.parse("filed")];
	await send({ status: "start", suffix: x, identity: made, claim: claimOf() });
	await send({ status: "start", suffix: xa, identity: filed, claim: claimOf({ above: 1n }) });
	await settled();
	let shown: Identity.Valid | undefined;
	for (;;) {
		const next = await Promise.race([narrow.announced.next(), settled().then(() => undefined)]);
		if (!next) break;
		shown = next.route.identity;
	}
	const consumed = await trackRequest(xa, 0);
	expect(consumed.request).toMatchObject({ identity: filed });
	expect(shown).toBe(filed);

	consumed.consumed.close();
	narrow.announced.close();
	announced.close();
	subscriber.close();
	await consumed.info;
});

test("a lite-07 claim ranks by its priority before its cost, and last while it drains", async () => {
	const { subscriber, announced, send } = await routedStream();
	const room = Path.from("room");
	const [a, b] = [Identity.parse("a"), Identity.parse("b")];
	await send({ status: "start", suffix: room, identity: a, claim: claimOf({ priority: -10 }) });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "start", route: { identity: a } });
	await send({ status: "start", suffix: room, identity: b, claim: claimOf({ cost: 5n }) });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "restart", route: { identity: b } });

	// A node on the way to the dearer one sent GOAWAY: it ranks last, whatever its priority.
	await send({ status: "change", id: 1n, claim: claimOf({ cost: 5n, draining: true }) });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "restart", route: { identity: a } });

	announced.close();
	subscriber.close();
});

// At the ANNOUNCE_OK answering an edit, both ends drop every claim within a prefix it removed:
// the peer never ended them, so they go offline, and it tells again what the added prefix covers.
test("a lite-07 edit drops the claims within a prefix it removed", async () => {
	const { subscriber, announced, send, edits, settled } = await routedStream(undefined, Path.from("a/b"));
	const [ab, abc] = [Path.from("a/b"), Path.from("a/b/c")];
	expect(edits).toEqual([{ remove: [], add: [{ prefix: ab, hidden: false }] }]);
	const i = Identity.parse("i");
	await send({ status: "start", suffix: abc, identity: i, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: abc, kind: "start" });

	// A wider reader moves the request up, which removes the narrower prefix.
	const wide = subscriber.wireRoutes(Path.from("a"));
	await settled();
	expect(edits[1]).toEqual({ remove: [0n], add: [{ prefix: Path.from("a"), hidden: false }] });
	expect(await announced.next()).toMatchObject({ prefix: abc, kind: "offline" });

	// The Announce ID the dropped claim held is retired on both ends.
	await send({ status: "start", suffix: abc, identity: i, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: abc, kind: "start" });
	expect(await wide.next()).toMatchObject({ prefix: abc, kind: "start" });
	await send({ status: "endedId", id: 1n, lost: false });
	expect(await announced.next()).toMatchObject({ prefix: abc, kind: "end" });

	wide.close();
	announced.close();
	subscriber.close();
});

// A path that resolves to none this node can hold is refused alone: its Announce ID still counts.
test("a lite-07 claim at a path too deep to hold is refused alone", async () => {
	const { subscriber, announced, send } = await routedStream();
	const deep = Path.from(Array.from({ length: 32 }, () => "a").join("/"));
	const i = Identity.parse("i");
	await send({ status: "start", suffix: deep, identity: i, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: deep, kind: "start" });
	// The whole of the base, and a segment more.
	await send({
		status: "start",
		suffix: Path.from("b"),
		pathBase: { distance: 1n, keep: 32 },
		identity: i,
		claim: claimOf(),
	});
	const room = Path.from("room");
	await send({ status: "start", suffix: room, identity: i, claim: claimOf() });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "start" });
	await send({ status: "endedId", id: 1n, lost: false });
	await send({ status: "endedId", id: 2n, lost: false });
	expect(await announced.next()).toMatchObject({ prefix: room, kind: "end" });

	announced.close();
	subscriber.close();
});

// Each closes the session: a violation on the peer's Announce Stream is the peer breaking it.
test.each([
	[
		"one identity claiming a path twice",
		[
			{ status: "start", suffix: Path.from("room"), identity: Identity.parse("a"), claim: ownClaim(0n) },
			{ status: "start", suffix: Path.from("room"), identity: Identity.parse("a"), claim: ownClaim(0n) },
		],
	],
	[
		"a claim further above its path than the path is deep",
		[{ status: "start", suffix: Path.from("room"), identity: Identity.parse("a"), claim: ownClaim(0n, 2n) }],
	],
	["an update of an unknown claim", [{ status: "change", id: 0n, claim: ownClaim(0n) }]],
	["an end of an unknown claim", [{ status: "endedId", id: 0n, lost: false }]],
	["a claim without an identity", [{ status: "active", suffix: Path.from("room") }]],
	["a SYNCED for a Prefix ID never asked for", [{ status: "synced", prefix: 1n }]],
	[
		"a second SYNCED for one Prefix ID",
		[
			{ status: "synced", prefix: 0n },
			{ status: "synced", prefix: 0n },
		],
	],
	["an ANNOUNCE_OK answering no ANNOUNCE_REQUEST", [{ status: "ok" }]],
] as [string, AnnounceBroadcast[]][])("lite-07 %s is a violation", async (_, messages) => {
	const { subscriber, announced, closes } = await routedStream();
	expect(closes).toEqual([]);
	// Every message before the last is one the peer may send.
	for (const msg of messages.slice(0, -1)) await subscriber.announce(msg);
	expect(closes).toEqual([]);
	const last = messages[messages.length - 1];
	await expect(subscriber.announce(last)).rejects.toThrow(ProtocolViolation);
	announced.close();
	subscriber.close();
});

// Only two nodes that both declared a Node ID exchange routes, and this one declares none.
test.each([
	["ANNOUNCE_FLOOR", [3, 2, 0, 0]],
	["ROUTE", [7, 7, 1, 5, 9, 0, 0, 0x80, 1]],
	["ROUTE_END", [8, 1, 0]],
	["DEAD", [9, 5, 5, 9, 0, 6, 9]],
	["DRAIN", [10, 2, 5, 9]],
])("lite-07 %s to a node that declared no Node ID is a violation", async (_, bytes) => {
	const { subscriber, announced, raw, closes } = await routedStream();
	await raw(bytes);
	await expect(announced.next()).rejects.toThrow(ProtocolViolation);
	expect(closes).toHaveLength(1);
	expect(closes[0]?.closeCode).toBe(SessionCode.ProtocolViolation);
	announced.close();
	subscriber.close();
});

// Readers joining a copy whose live range already covers their max age send nothing upstream, before
// its answer or after: the one answer places them all, whatever each max age. One wider than any
// before it retunes that range, once.
test("a lite-07 copy asks upstream once for every live join its range covers", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const join = (max: number) =>
		broadcast.track("video").subscribe({ ranges: [{ start: { live: { min: null, max: Duration.millis(max) } } }] });
	const readers = [join(2000)];
	const starts = () => readers.map((reader) => hooks.servingResolved(reader)[0]?.start);
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		await request.reading;
		await drainReactions();
		const established = request.written.length;
		readers.push(join(2000), join(500));
		await drainReactions();
		expect(starts()).toEqual([undefined, undefined, undefined]);
		const largest: Edge = { position: { group: 20n, frame: 1 }, ended: false };
		await respond(request, version, [{ start: answer(version, 18n, 0n, largest) }]);
		readers.push(join(2000), join(1000), join(0));
		await drainReactions();
		expect(starts()).toEqual([18n, 18n, 18n, 18n, 18n, 20n]);
		expect(request.written.length).toBe(established);

		readers.push(join(5000), join(5000));
		while (request.written.length === established) await drainReactions();
		const update = await SubscribeUpdate.decode(
			new Reader(undefined, new Uint8Array(Buffer.concat(request.written.slice(established))), version),
			version,
		);
		expect([update.remove, update.ranges]).toEqual([[], []]);
		expect(update.retune).toEqual([[0n, { priority: 0, order: "descending", max: 5000 }]]);
		expect(request.written.length).toBe(established + 1);
		expect(starts().slice(-2)).toEqual([18n, 18n]);
	} finally {
		for (const reader of readers) reader.close();
		broadcast.close();
		subscriber.close();
	}
});

// A live join widened before the track's first group starts on the one answer to the range it retuned
// in place, asking nothing more. Mirrors the Rust
// `lite07_a_join_retuned_before_the_first_group_starts_on_its_answer`.
test("a lite-07 join retuned before the first group starts on its answer", async () => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const within = (max: number) => ({ ranges: [{ start: { live: { min: null, max: Duration.millis(max) } } }] });
	const track = broadcast.track("audio").subscribe(within(10_000));
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version);
		const request = await opened(1);
		const sent = new Reader(request.outbound, undefined, version);
		expect(await sent.u53()).toBe(StreamId.Subscribe);
		expect((await Subscribe.decode(sent, version)).ranges).toEqual([live(10_000)]);
		await request.reading;

		track.update(within(10_140));
		const update = await SubscribeUpdate.decode(sent, version);
		expect([update.remove, update.ranges]).toEqual([[], []]);
		expect(update.retune).toEqual([[0n, { priority: 0, order: "descending", max: 10_140 }]]);
		await drainReactions();
		const written = request.written.length;
		expect(hooks.servingResolved(track)[0]).toBeUndefined();

		const largest: Edge = { position: { group: 20n, frame: 0 }, ended: false };
		await respond(request, version, [{ start: answer(version, 20n, 0n, largest) }]);
		await drainReactions();
		expect(hooks.servingResolved(track)[0]?.start).toBe(20n);
		expect(request.written.length).toBe(written);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
	}
});

test("an old OK cannot release a region revoked and granted again", async () => {
	const tally = new Tally();
	const grant = new GrantView(() => tally);
	const region = { publish: new Path.Prefixes(), subscribe: Path.Prefixes.parse(["a"]) };
	const { subscriber, ok, settle } = announceHarness(Version.DRAFT_07, 1n, grant);
	const all = subscriber.wireRoutes();
	try {
		await ok();
		await subscriber.announce({ status: "synced", prefix: 0n });
		const change = async (before?: Grant, after?: Grant) => {
			tally.replace(before, after);
			grant.revision.update((n) => n + 1);
			await settle();
		};
		await change(undefined, region);
		expect(all.synced.peek()).toBe(false);
		await change(region);
		expect(all.synced.peek()).toBe(true);
		await change(undefined, region);
		await ok();
		expect(all.synced.peek()).toBe(false);
		await ok();
		expect(all.synced.peek()).toBe(true);
	} finally {
		all.close();
		subscriber.close();
	}
});

// TEMPORARY MIGRATION, delete in 0.23: `moq-cli` 0.22.0-0.22.4 closed each video group with an empty
// frame at the next group's start, then ended the group there. Both groups arrive whole, whichever
// lands first: a successor overtaking the marker reset live groups 46 frames in. A frame past that
// start still fails its group. Mirrors the Rust `a_relay_forwards_a_released_end_marker`.
test.each([
	["after the marker", false, 0n],
	["before the marker", true, 0n],
	["before a frame past its start", true, 1n],
])("a lite-07 group whose successor lands %s", async (_, overtakes, past) => {
	const version = Version.DRAFT_07;
	const { quic, streams, opened } = fakeSession();
	const subscriber = new Subscriber(quic, version, toHop(1n));
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe({ ranges: [{}] });
	const timestamps = async (group: Awaited<ReturnType<typeof track.recvGroup>>) => {
		const out: number[] = [];
		for (let frame = await group?.readFrame(); frame; frame = await group?.readFrame())
			out.push(frame.timestamp.value);
		return out;
	};
	const delta = (ticks: bigint, payload: Uint8Array) =>
		Writer.collect(version, async (w) => {
			await w.u53(payload.byteLength + 1);
			await w.u62(ticks);
			await w.write(payload);
		});
	try {
		await opened(0);
		await answerTrackInfo(streams[0], version, 1000);
		await (await opened(1)).reading;

		const lower = handStream(version);
		lower.write(await liteFrame(new Uint8Array([1])));
		for (let i = 1; i < 46; i++) lower.write(await delta(1n, new Uint8Array([1])));
		const running = subscriber.runGroup(new Group({ subscribe: 0n, key: 1000n }), lower.reader);
		const first = await track.recvGroup();
		// The marker, an empty legacy frame, then the End at its own time.
		const close = async () => {
			const marker = await delta(1n + past, new Uint8Array([0]));
			const end = await Writer.collect(version, async (w) => {
				await w.u53(0);
				await w.u62(0n);
			});
			// All in one turn: a frame past the start fails the group, which closes the stream.
			lower.write(marker);
			lower.write(end);
			lower.finish();
			await running;
		};
		const succeed = async () => {
			const higher = handStream(version);
			higher.write(await liteFrame(new Uint8Array([2])));
			higher.finish();
			await subscriber.runGroup(new Group({ subscribe: 0n, key: 1046n }), higher.reader);
		};
		if (overtakes) {
			await succeed();
			await close();
		} else {
			await close();
			await succeed();
		}

		const second = await track.recvGroup();
		expect(second?.start).toBe(1046n);
		expect(await timestamps(second)).toEqual([1046]);
		if (past > 0n) {
			expect(await first?.closed).toBeInstanceOf(TimestampMismatch);
		} else {
			expect(await timestamps(first)).toEqual(Array.from({ length: 47 }, (_, i) => 1000 + i));
			expect(first?.end).toBe(1046n);
		}
	} finally {
		track.close();
		subscriber.close();
	}
});
