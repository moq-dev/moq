import { afterEach, beforeEach, expect, mock, spyOn, test } from "bun:test";
import { Duration, type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { type Getter, Signal } from "@moq/signals";
import type { Grant } from "../auth.ts";
import { Producer as BroadcastProducer, type Tracks } from "../broadcast.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { fromTransport, NotFound, SessionCode, StreamCode, StreamError } from "../error.ts";
import { randomHop } from "../hop.ts";
import * as Identity from "../identity.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair, waitFor } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Front } from "../resume.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { Timescale } from "../time.ts";
import { LIMITS, type Limits } from "../util/limits.ts";
import { wireOf } from "../wire.ts";
import { DatagramsInfo } from "./datagram.ts";
import { Publisher } from "./publisher.ts";
import { StreamId } from "./stream.ts";
import { Subscriber } from "./subscriber.ts";
import { TrackInfo } from "./track.ts";
import { decodeTracksEventMaybe, encodeTracksEvent, type TracksEvent, Tracks as TracksMessage } from "./tracks.ts";
import { ALPN_06, ALPN_07, Version } from "./version.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

const url = new URL("https://localhost:4443/test");
const version = Version.DRAFT_07;

afterEach(() => mock.restore());

/** Lets queued microtasks, signal notifications, and mock stream deliveries run. */
function settle(): Promise<void> {
	return yieldNow();
}

async function bytes(f: (w: Writer) => Promise<void>): Promise<Uint8Array> {
	const chunks: number[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({ write: (chunk) => void chunks.push(...chunk) }),
		version,
	);
	await f(writer);
	writer.close();
	await writer.closed;
	return Uint8Array.from(chunks);
}

function format(event: Awaited<ReturnType<Tracks["next"]>>): string {
	if (!event) return "end";
	if (event.kind === "synced") return "synced";
	return `${event.kind === "added" ? "+" : "-"}${event.name}`;
}

/** The next event of a listing, formatted like the model tests, or the error that ended it. */
async function next(tracks: Tracks): Promise<string> {
	try {
		return format(await tracks.next());
	} catch (err) {
		return `error: ${err instanceof StreamError ? err.code : String(err)}`;
	}
}

test("SYNCED is an empty type four, and an unknown event is refused", async () => {
	expect(await bytes((w) => encodeTracksEvent(w, { kind: "synced" }, version))).toEqual(new Uint8Array([4, 0]));
	await expect(
		decodeTracksEventMaybe(new Reader(undefined, new Uint8Array([3, 0]), version), version),
	).rejects.toThrow("unknown tracks event");
	await expect(
		decodeTracksEventMaybe(new Reader(undefined, new Uint8Array([4, 1, 0]), version), version),
	).rejects.toThrow("too few bytes");
});

test("events and the request round-trip", async () => {
	const events: TracksEvent[] = [
		{
			kind: "added",
			name: "video",
			type: "track",
			info: new TrackInfo({ priority: 3, refresh: 4, maxAge: 2000, timescale: 1_000_000 }),
		},
		{ kind: "removed", name: "video", type: "track" },
		{ kind: "finished", name: "audio", type: "track" },
		{ kind: "synced" },
	];
	const encoded = await bytes(async (w) => {
		for (const event of events) await encodeTracksEvent(w, event, version);
	});
	const reader = new Reader(undefined, encoded, version);
	const added = await decodeTracksEventMaybe(reader, version);
	expect(added).toMatchObject({
		kind: "added",
		name: "video",
		type: "track",
		info: { priority: 3, refresh: 4, maxAge: 2000 },
	});
	expect(added?.kind === "added" && added.info.timescale).toBe(Timescale(1_000_000));
	expect(await decodeTracksEventMaybe(reader, version)).toEqual({ kind: "removed", name: "video", type: "track" });
	expect(await decodeTracksEventMaybe(reader, version)).toEqual({ kind: "finished", name: "audio", type: "track" });
	expect(await decodeTracksEventMaybe(reader, version)).toEqual({ kind: "synced" });
	expect(await decodeTracksEventMaybe(reader, version)).toBeUndefined();

	const identity = Identity.parse("01900000-0000-7000-8000-000000000001");
	const request = await bytes((w) => new TracksMessage(Path.from("room/alice"), identity).encode(w, version));
	const got = await TracksMessage.decode(new Reader(undefined, request, version), version);
	expect(got.broadcast).toBe(Path.from("room/alice"));
	expect(got.identity).toBe(identity);
});

test("a datagram track's events carry its kind ahead of its name", async () => {
	const info = new DatagramsInfo({ priority: 0 });
	// Type, length, kind 1, name "a", then DATAGRAMS_INFO: length 2, priority 0x80, no timescale.
	expect(
		await bytes((w) => encodeTracksEvent(w, { kind: "added", name: "a", type: "datagrams", info }, version)),
	).toEqual(new Uint8Array([0x00, 0x06, 0x01, 0x01, 0x61, 0x02, 0x80, 0x00]));
	expect(
		await bytes((w) => encodeTracksEvent(w, { kind: "removed", name: "a", type: "datagrams" }, version)),
	).toEqual(new Uint8Array([0x01, 0x03, 0x01, 0x01, 0x61]));

	const events: TracksEvent[] = [
		{
			kind: "added",
			name: "a",
			type: "datagrams",
			info: new DatagramsInfo({ priority: -2, timescale: Timescale.MILLI }),
		},
		{ kind: "finished", name: "a", type: "datagrams" },
		{ kind: "removed", name: "a", type: "datagrams" },
	];
	const encoded = await bytes(async (w) => {
		for (const event of events) await encodeTracksEvent(w, event, version);
	});
	const reader = new Reader(undefined, encoded, version);
	const added = await decodeTracksEventMaybe(reader, version);
	expect(added).toMatchObject({ kind: "added", name: "a", type: "datagrams", info: { priority: -2 } });
	expect(added?.kind === "added" && added.info.timescale).toBe(Timescale.MILLI);
	expect(await decodeTracksEventMaybe(reader, version)).toEqual({ kind: "finished", name: "a", type: "datagrams" });
	expect(await decodeTracksEventMaybe(reader, version)).toEqual({ kind: "removed", name: "a", type: "datagrams" });

	// Any kind but the two is malformed.
	for (const typ of [0x00, 0x01, 0x02]) {
		await expect(
			decodeTracksEventMaybe(
				new Reader(undefined, new Uint8Array([typ, 0x03, 0x02, 0x01, 0x61]), version),
				version,
			),
		).rejects.toThrow("unknown listed track kind");
	}
});

test("older versions have no tracks stream", async () => {
	await expect(bytes((w) => new TracksMessage(Path.from("room")).encode(w, Version.DRAFT_06))).rejects.toThrow(
		"not supported",
	);
	await expect(bytes((w) => encodeTracksEvent(w, { kind: "synced" }, Version.DRAFT_06))).rejects.toThrow(
		"not supported",
	);
});

/** A lite-07 subscriber whose publisher the test plays by hand. */
function handPlayed({ limits, grant }: { limits?: Limits; grant?: Getter<Grant | undefined> } = {}) {
	const pair = createMockTransportPair(ALPN_07);
	const closing = spyOn(pair.client, "close");
	const subscriber = new Subscriber(
		pair.client,
		version,
		randomHop(),
		undefined,
		undefined,
		undefined,
		grant,
		limits,
	);
	// The TRACKS request the subscriber opens next.
	const listed = async () => {
		const stream = await Stream.accept(pair.server, version);
		if (!stream) throw new Error("the subscriber never listed");
		expect(await stream.reader.u53()).toBe(StreamId.Tracks);
		const msg = await TracksMessage.decode(stream.reader, version);
		return {
			msg,
			stream,
			send: (event: TracksEvent) => encodeTracksEvent(stream.writer, event, version),
		};
	};
	return { pair, closing, subscriber, listed };
}

const info = new TrackInfo({ priority: 2, timescale: 1000 });

test("a session forwards the peer's tracks as they arrive, and syncs when the peer does", async () => {
	const { subscriber, listed } = handPlayed();
	const remote = subscriber.consume(Path.from("room"));
	const tracks = remote.tracks();

	const peer = await listed();
	expect(peer.msg.broadcast).toBe(Path.from("room"));
	await peer.send({ kind: "added", name: "a", type: "track", info });
	const added = await tracks.next();
	expect(added).toMatchObject({
		kind: "added",
		name: "a",
		type: "track",
		info: { priority: 2, timescale: Timescale.MILLI },
	});
	await peer.send({ kind: "synced" });
	expect(await next(tracks)).toBe("synced");
	await peer.send({ kind: "added", name: "b", type: "track", info });
	expect(await next(tracks)).toBe("+b");
	await peer.send({ kind: "removed", name: "b", type: "track" });
	expect(await next(tracks)).toBe("-b");

	// A datagram track of a listed name is a track apart.
	await peer.send({ kind: "added", name: "a", type: "datagrams", info: new DatagramsInfo({ priority: 1 }) });
	expect(await tracks.next()).toEqual({
		kind: "added",
		name: "a",
		type: "datagrams",
		info: { priority: 1, timescale: null },
	});
	await peer.send({ kind: "removed", name: "a", type: "track" });
	expect(await tracks.next()).toEqual({ kind: "removed", name: "a", type: "track" });
	await peer.send({ kind: "finished", name: "a", type: "datagrams" });
	expect(await tracks.next()).toEqual({ kind: "finished", name: "a", type: "datagrams" });

	// The peer's broadcast ended: so does the listing, whether or not its retraction arrived.
	peer.stream.writer.close();
	expect(await next(tracks)).toBe("end");
	expect(remote.closed.peek()).toBeUndefined();
	// The requester FINs its half too, so the stream does not linger half-open.
	expect(await peer.stream.reader.done()).toBe(true);
});

test("every listing of a broadcast shares one TRACKS stream, cancelled once unused", async () => {
	const { subscriber, listed, pair } = handPlayed();
	const remote = subscriber.consume(Path.from("room"));
	const first = remote.tracks();
	const peer = await listed();
	await peer.send({ kind: "added", name: "a", type: "track", info });
	await peer.send({ kind: "synced" });
	expect(await next(first)).toBe("+a");
	expect(await next(first)).toBe("synced");

	// A second reader, through a shared handle too, joins the same stream with what it holds.
	const second = subscriber.consume(Path.from("room")).tracks();
	expect(await next(second)).toBe("+a");
	expect(await next(second)).toBe("synced");
	let opened = false;
	const another = Stream.accept(pair.server, version).then((stream) => {
		opened = true;
		return stream;
	});
	await settle();
	expect(opened).toBe(false);

	let cancelled = false;
	void peer.stream.reader.done().then(
		() => (cancelled = true),
		() => (cancelled = true),
	);
	first.close();
	await settle();
	expect(cancelled).toBe(false);
	// The last reader leaving ends the requester's side.
	second.close();
	await settle();
	expect(cancelled).toBe(true);

	// A later reader asks again.
	const third = remote.tracks();
	await another;
	expect(opened).toBe(true);
	third.close();
});

test("a peer's malformed listing closes the session", async () => {
	for (const events of [
		[
			{ kind: "added", name: "a", type: "track", info } as const,
			{ kind: "added", name: "a", type: "track", info } as const,
		],
		[{ kind: "removed", name: "a", type: "track" } as const],
		[{ kind: "synced" } as const, { kind: "synced" } as const],
		[{ kind: "synced" } as const, { kind: "incomplete" } as const],
	]) {
		const { subscriber, listed, closing } = handPlayed();
		const tracks = subscriber.consume(Path.from("room")).tracks();
		const peer = await listed();
		for (const event of events) await peer.send(event);
		let event: string;
		do event = await next(tracks);
		while (event === "synced" || event.startsWith("+"));
		expect(event).toMatch(/^error: /);
		expect(closing).toHaveBeenCalledWith(expect.objectContaining({ closeCode: SessionCode.ProtocolViolation }));
	}
});

test("a listing past the tracks cap is reset, and the session stays", async () => {
	const cap = 3;
	const { subscriber, listed, closing } = handPlayed({ limits: { ...LIMITS, tracks: cap } });
	const tracks = subscriber.consume(Path.from("room")).tracks();
	const peer = await listed();
	// Read in step: the reset withdraws whatever adds are still unread.
	for (let i = 0; i < cap; i++) {
		await peer.send({ kind: "added", name: `t${i}`, type: "track", info });
		expect(await next(tracks)).toBe(`+t${i}`);
	}
	await peer.send({ kind: "added", name: `t${cap}`, type: "track", info });
	expect(await next(tracks)).toMatch(/^error: /);
	await settle();
	expect(closing).not.toHaveBeenCalled();
	// The reset released every slot: another listing lists the whole cap again.
	const again = subscriber.consume(Path.from("room")).tracks();
	const retry = await listed();
	for (let i = 0; i < cap; i++) await retry.send({ kind: "added", name: `t${i}`, type: "track", info });
	await retry.send({ kind: "synced" });
	for (let i = 0; i < cap; i++) expect(await next(again)).toBe(`+t${i}`);
	expect(await next(again)).toBe("synced");
	again.close();
});

test("a front reports the local listing limit while its session stays open", async () => {
	const { subscriber, listed, closing } = handPlayed({ limits: { ...LIMITS, tracks: 0 } });
	const front = new Front();
	front.serve(subscriber.consume(Path.from("room")));
	const tracks = front.consumer.tracks();
	try {
		const peer = await listed();
		await peer.send({ kind: "added", name: "a", type: "track", info });
		await expect(tracks.next()).rejects.toThrow("too many listed tracks");
		expect(closing).not.toHaveBeenCalled();
	} finally {
		tracks.close();
		front.consumer.close();
		subscriber.close();
	}
});

test("a listing draws on the tracks cap, not the announces cap", async () => {
	const { subscriber, listed, closing } = handPlayed({ limits: { ...LIMITS, announces: 0 } });
	const tracks = subscriber.consume(Path.from("room")).tracks();
	const peer = await listed();
	for (let i = 0; i < 3; i++) await peer.send({ kind: "added", name: `t${i}`, type: "track", info });
	await peer.send({ kind: "synced" });
	for (let i = 0; i < 3; i++) expect(await next(tracks)).toBe(`+t${i}`);
	expect(await next(tracks)).toBe("synced");
	expect(closing).not.toHaveBeenCalled();
	tracks.close();
});

// The budget's CPU slice is stubbed to pass on every check, so the yield does not depend on load
// and a short flood still spans many slices.
// biome-ignore lint/style/noRestrictedGlobals: stubs the host CPU clock the budget reads.
const host = performance;
test("a flood of a peer's listing churn yields to the host's tasks", async () => {
	// Starts from the real time, since the shared budget may hold a real slice start.
	let fakeNow = host.now();
	spyOn(host, "now").mockImplementation(() => (fakeNow += 5));
	const { subscriber, listed } = handPlayed();
	const tracks = subscriber.consume(Path.from("room")).tracks();
	const peer = await listed();
	// Churn of one name never reaches the tracks cap, so only the budget bounds it.
	const flood = await bytes(async (w) => {
		await encodeTracksEvent(w, { kind: "added", name: "first", type: "track", info }, version);
		for (let i = 0; i < 1024; i++) {
			await encodeTracksEvent(w, { kind: "added", name: "churn", type: "track", info }, version);
			await encodeTracksEvent(w, { kind: "removed", name: "churn", type: "track" }, version);
		}
		await encodeTracksEvent(w, { kind: "added", name: "last", type: "track", info }, version);
	});
	await peer.stream.writer.write(flood);
	expect(await next(tracks)).toBe("+first");
	// The receiver is mid-flood: a task queued now runs before it reaches the end.
	let last = false;
	let ranFirst: boolean | undefined;
	void yieldNow().then(() => {
		ranFirst = !last;
	});
	let event: string;
	do event = await next(tracks);
	while (event !== "+last");
	last = true;
	await settle();
	expect(ranFirst).toBe(true);
	tracks.close();
});

test("a version without the Tracks Stream refuses the listing", async () => {
	const pair = createMockTransportPair();
	const subscriber = new Subscriber(pair.client, Version.DRAFT_06, randomHop());
	const tracks = subscriber.consume(Path.from("room")).tracks();
	expect(await next(tracks)).toBe("error: Error: track listing requires moq-lite-07 or newer");
});

function scoped(prefix: string): Grant {
	return { publish: new Path.Prefixes(), subscribe: new Path.Prefixes([Path.Prefix.parse(prefix)]) };
}

test("a listing our grant does not cover is refused, and never reaches the wire", async () => {
	const { subscriber, pair } = handPlayed({ grant: new Signal<Grant | undefined>(scoped("other")) });
	const tracks = subscriber.consume(Path.from("room")).tracks();
	expect(await next(tracks)).toBe(`error: ${StreamCode.Unauthorized}`);
	expect(pair.client.sendStreams.bidi).toHaveLength(0);
});

test("a grant that stops covering a listing resets it with UNAUTHORIZED, and the session stays", async () => {
	const grant = new Signal<Grant | undefined>(scoped("room"));
	const { subscriber, listed, closing } = handPlayed({ grant });
	const tracks = subscriber.consume(Path.from("room")).tracks();
	const peer = await listed();
	await peer.send({ kind: "added", name: "a", type: "track", info });
	expect(await next(tracks)).toBe("+a");

	grant.set(scoped("other"));
	expect(await next(tracks)).toBe(`error: ${StreamCode.Unauthorized}`);
	const reset = await peer.stream.reader.done().then(
		() => undefined,
		(err: unknown) => fromTransport(err),
	);
	expect((reset as StreamError).code).toBe(StreamCode.Unauthorized);
	expect(closing).not.toHaveBeenCalled();
});

/** A lite-07 publisher serving `origin`, answering TRACKS streams the test writes by hand. */
function publisher(origin: OriginProducer) {
	const pair = createMockTransportPair(ALPN_07);
	const closing = spyOn(pair.server, "close");
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const list = async (broadcast: string) => {
		const requester = await Stream.open(pair.client, { version });
		void (async () => {
			const stream = await Stream.accept(pair.server, version);
			if (!stream) throw new Error("no stream");
			expect(await stream.reader.u53()).toBe(StreamId.Tracks);
			await publisher.runTracks(await TracksMessage.decode(stream.reader, version), stream);
		})();
		await requester.writer.u53(StreamId.Tracks);
		await new TracksMessage(Path.from(broadcast)).encode(requester.writer, version);
		return {
			requester,
			next: async () => {
				try {
					const event = await decodeTracksEventMaybe(requester.reader, version);
					return event?.kind === "added"
						? `+${event.name}`
						: event?.kind === "removed"
							? `-${event.name}`
							: (event?.kind ?? "end");
				} catch (err) {
					const reset = fromTransport(err);
					return `reset: ${reset instanceof StreamError ? reset.code : reset.message}`;
				}
			},
		};
	};
	return { list, closing };
}

test("data after a TRACKS request closes the session", async () => {
	const origin = new OriginProducer();
	const broadcastRoute = origin.route(Path.from("room"));
	const broadcast = broadcastRoute.broadcast;
	defined(broadcast.createTrack("a"));
	const { list, closing } = publisher(origin);
	const listing = await list("room");
	expect(await listing.next()).toBe("+a");
	expect(await listing.next()).toBe("synced");
	await listing.requester.writer.u53(0);
	expect(await listing.next()).toMatch(/^reset: /);
	expect(closing).toHaveBeenCalledWith(expect.objectContaining({ closeCode: SessionCode.ProtocolViolation }));
	broadcast.close();
});

test("a publisher lists its broadcast's own tracks, never one served on request", async () => {
	const origin = new OriginProducer();
	const broadcastRoute = origin.route(Path.from("room"));
	const broadcast = broadcastRoute.broadcast;
	defined(broadcast.createTrack("a", { priority: 5 }));
	// Served on request: answered when asked, never listed.
	void wireOf(broadcast)
		.requested()
		.then((request) => request?.accept({}));
	const { list } = publisher(origin);
	const listing = await list("room");
	expect(await listing.next()).toBe("+a");
	expect(await listing.next()).toBe("synced");

	broadcast.consume().track("x").subscribe();
	defined(broadcast.createTrack("b"));
	expect(await listing.next()).toBe("+b");

	broadcast.close();
	expect(await listing.next()).toBe("end");
});

test("a newer listing of a broadcast on one session replaces the older", async () => {
	const origin = new OriginProducer();
	const broadcastRoute = origin.route(Path.from("room"));
	const broadcast = broadcastRoute.broadcast;
	defined(broadcast.createTrack("a"));
	const { list } = publisher(origin);
	const older = await list("room");
	expect(await older.next()).toBe("+a");
	expect(await older.next()).toBe("synced");
	const newer = await list("room");
	expect(await newer.next()).toBe("+a");
	expect(await newer.next()).toBe("synced");
	expect(await older.next()).toBe(`reset: ${StreamCode.Cancel}`);
	defined(broadcast.createTrack("b"));
	expect(await newer.next()).toBe("+b");
	broadcast.close();
});

test("a path served through a covering prefix route is NOT_FOUND", async () => {
	const origin = new OriginProducer();
	const dynamic = origin.claim(Path.from("room"));
	void (async () => {
		for await (const request of dynamic.requested()) {
			const served = new BroadcastProducer();
			defined(served.createTrack("video"));
			request.serve(served);
		}
	})();
	const { list } = publisher(origin);
	expect(await (await list("room/alice")).next()).toBe(`reset: ${StreamCode.NotFound}`);
	expect(await (await list("absent")).next()).toBe(`reset: ${StreamCode.Unroutable}`);
	// A broadcast above the path claims it too, though nothing is there.
	const exact = origin.route(Path.from("cam.hang"));
	expect(await (await list("cam.hang/transcode.hang")).next()).toBe(`reset: ${StreamCode.NotFound}`);
	exact.close();
	dynamic.close();
});

test("a local read through a covering prefix route is NOT_FOUND, and through its exact route lists", async () => {
	const origin = new OriginProducer();
	for (const prefix of ["room", "room/bob"]) {
		const dynamic = origin.claim(Path.from(prefix));
		void (async () => {
			for await (const request of dynamic.requested()) {
				const served = new BroadcastProducer();
				defined(served.createTrack("video"));
				request.serve(served);
			}
		})();
	}
	const consumer = origin.consume();
	const alice = consumer.request(Path.from("room/alice"));
	const bob = consumer.request(Path.from("room/bob"));
	await settle();

	const covered = alice.active.peek();
	if (!covered) throw new Error("expected the covering route to serve");
	expect(() => covered.tracks()).toThrow(NotFound);
	// Every handle cloned from it refuses too.
	expect(() => covered.clone().tracks()).toThrow(NotFound);

	const exact = bob.active.peek();
	if (!exact) throw new Error("expected the exact route to serve");
	const tracks = exact.tracks();
	expect(await next(tracks)).toBe("+video");
	expect(await next(tracks)).toBe("synced");
	tracks.close();
	origin.close();
});

test("a listing over a session carries each track's info, end to end", async () => {
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ transport: pair.server, url, publish: origin.consume() }),
	]);
	const broadcastRoute = origin.route(Path.from("room"));
	const broadcast = broadcastRoute.broadcast;
	defined(
		broadcast.createTrack("a", {
			timescale: Timescale.MILLI,
			maxAge: Duration.millis(3000),
			priority: 9,
			refresh: { ratio: 4, interval: Duration.millis(250) },
			compression: "deflate",
		}),
	);

	const tracks = wireOf(client).consume(Path.from("room")).tracks();
	expect(await tracks.next()).toEqual({
		kind: "added",
		name: "a",
		type: "track",
		info: {
			timescale: Timescale.MILLI,
			maxAge: Duration.millis(3000),
			priority: 9,
			refresh: { ratio: 4, interval: Duration.millis(250) },
			compression: "deflate",
		},
	});
	expect(await next(tracks)).toBe("synced");
	defined(broadcast.createTrack("b"));
	expect(await next(tracks)).toBe("+b");
	broadcast.removeTrack("a");
	expect(await next(tracks)).toBe("-a");
	const datagrams = defined(broadcast.createDatagrams("a", { timescale: Timescale.MILLI, priority: 3 }));
	expect(await tracks.next()).toEqual({
		kind: "added",
		name: "a",
		type: "datagrams",
		info: { timescale: Timescale.MILLI, priority: 3 },
	});
	datagrams.finish();
	expect(await tracks.next()).toEqual({ kind: "finished", name: "a", type: "datagrams" });
	broadcast.close();
	expect(await next(tracks)).toBe("end");
	client.abort();
	server.abort();
});

test("an identity-pinned front lists its serving route's tracks", async () => {
	const pair = createMockTransportPair(ALPN_07);
	const serverOrigin = new OriginProducer();
	const clientOrigin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client, consume: clientOrigin }),
		accept({ transport: pair.server, url, publish: serverOrigin.consume() }),
	]);
	const broadcastRoute = serverOrigin.route(Path.from("room"), {
		hidden: true,
		identity: { id: Identity.parse("01900000-0000-7000-8000-000000000001"), epoch: 0n },
	});
	const broadcast = broadcastRoute.broadcast;
	defined(broadcast.createTrack("a"));
	broadcastRoute.announce();

	const reader = clientOrigin.consume();
	const announced = reader.wireRoutes();
	expect(await announced.next()).toMatchObject({ prefix: Path.from("room"), kind: "start" });
	const request = reader.request(Path.from("room"));
	// An unpinned request holds its answer until the session reports its initial routes synced.
	const front = defined(await waitFor(request.active, (front) => front !== undefined));
	const tracks = front.tracks();
	// The front syncs with its source's listing, which syncs when the peer does.
	expect(await next(tracks)).toBe("+a");
	expect(await next(tracks)).toBe("synced");
	defined(broadcast.createTrack("b"));
	expect(await next(tracks)).toBe("+b");
	tracks.close();
	request.close();
	announced.close();
	broadcast.close();
	client.abort();
	server.abort();
});

test("a front pinned to a named identity served through a covering prefix route is NOT_FOUND", async () => {
	const origin = new OriginProducer();
	const dynamic = origin.claim(Path.from("room"), { identity: { id: Identity.parse("named"), epoch: 0n } });
	void (async () => {
		for await (const request of dynamic.requested()) {
			const served = new BroadcastProducer();
			defined(served.createTrack("video"));
			request.serve(served);
		}
	})();
	const request = origin.consume().request(Path.from("room/alice"));
	await settle();
	const front = request.active.peek();
	if (!front) throw new Error("expected the covering route to serve");
	expect(() => front.tracks()).toThrow(NotFound);
	// A later reader asks again, and is refused again.
	expect(() => front.tracks()).toThrow(NotFound);
	request.close();
	origin.close();
});

test("lite-06 cannot list over a session", async () => {
	const pair = createMockTransportPair(ALPN_06);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ transport: pair.server, url, publish: origin.consume() }),
	]);
	const broadcastRoute = origin.route(Path.from("room"));
	const broadcast = broadcastRoute.broadcast;
	const tracks = wireOf(client).consume(Path.from("room")).tracks();
	expect(await next(tracks)).toMatch(/requires moq-lite-07/);
	broadcast.close();
	client.abort();
	server.abort();
});

test("a synced listing loses and regains completeness through lite-07 and a front", async () => {
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const route = origin.route(Path.from("room"));
	const lister = wireOf(route.broadcast).lister();
	lister.synced();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ transport: pair.server, url, publish: origin.consume() }),
	]);
	const front = new Front();
	front.serve(wireOf(client).consume(Path.from("room")));
	const tracks = front.consumer.tracks();
	const legacy = front.consumer.tracks();
	try {
		expect(await hooks.nextTracksUpdate(tracks)).toEqual({ kind: "synced" });
		expect(await next(legacy)).toBe("synced");
		lister.unsync();
		expect(await hooks.nextTracksUpdate(tracks)).toEqual({ kind: "incomplete" });
		defined(route.broadcast.createTrack("late"));
		expect(await hooks.nextTracksUpdate(tracks)).toMatchObject({ kind: "added", name: "late" });
		expect(await next(legacy)).toBe("+late");
		lister.synced();
		expect(await hooks.nextTracksUpdate(tracks)).toEqual({ kind: "synced" });
		route.broadcast.removeTrack("late");
		expect(await next(legacy)).toBe("-late");
	} finally {
		tracks.close();
		legacy.close();
		front.consumer.close();
		origin.close();
		client.abort();
		server.abort();
	}
});
