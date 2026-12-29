import { expect, mock, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { type Getter, Signal } from "@moq/signals";
import type { Grant } from "../auth.ts";
import { Producer as BroadcastProducer } from "../broadcast.ts";
import { DEFAULT_EXPIRY } from "../cache.ts";
import { askedFirst, countReads } from "../claim.test-util.ts";
import { useManualClock } from "../clock.test-util.ts";
import { accept as acceptSession, connect as connectSession } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import {
	fromTransport,
	ProtocolViolation,
	SessionCode,
	SessionError,
	StreamCode,
	StreamError,
	toStreamCode,
} from "../error.ts";
import { Consumer as GroupConsumer, type Producer as GroupProducer } from "../group.ts";
import { randomHop } from "../hop.ts";
import * as Identity from "../identity.ts";
import { type DropRun, hooks, staleHole } from "../internal.ts";
import { createMockTransportPair, type MockTransport, settlesWithin, textFrame } from "../mock.ts";
import { lines } from "../open.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { sendOrder } from "../priority.ts";
import { Front } from "../resume.ts";
import { Reader, Readers, Stream, Writer, writeBudget } from "../stream.ts";
import { LATEST, topPolicy, withMax } from "../subscription.test-util.ts";
import { Timescale, Timestamp } from "../time.ts";
import type * as Track from "../track.ts";
import { createOptions } from "../transport.test-util.ts";
import { RESERVED } from "../util/key.ts";
import { wireOf } from "../wire.ts";
import { type AnnounceBroadcast, AnnounceRequest, decodeAnnounceBroadcast, ownClaim } from "./announce.ts";
import { Group as GroupMessage } from "./group.ts";
import { Probe as ProbeMessage } from "./probe.ts";
import { Publisher } from "./publisher.ts";
import { DataType } from "./stream.ts";
import * as subscribeModule from "./subscribe.ts";
import {
	decodeSubscribeResponse,
	decodeSubscribeResponseMaybe,
	liveAnchor,
	Subscribe,
	type SubscribeEnd,
	type SubscribeResponse,
	type SubscribeStart,
	SubscribeUpdate,
	type WireAnchor,
	type WireRange,
} from "./subscribe.ts";
import { TrackInfo, Track as TrackMessage } from "./track.ts";
import {
	ALPN_05,
	ALPN_06,
	ALPN_07,
	hasLengthFirst,
	hasRanges,
	hasSkip,
	keepsSubscribeOpen,
	Version,
	versionName,
} from "./version.ts";

const manual = useManualClock();

function publish(origin: OriginProducer, path: Path.Valid) {
	const broadcastRoute = origin.route(path);
	const broadcast = broadcastRoute.broadcast;
	return broadcast;
}

// Scheduling tests intentionally stall groups, so keep latency enforcement out of their scope.
const TEST_MAX_DELAY_MS = 30_000;

function replaySubscribe(props: ConstructorParameters<typeof Subscribe>[0]) {
	return new Subscribe({ ...props, maxDelay: TEST_MAX_DELAY_MS });
}

function replayUpdate(props: ConstructorParameters<typeof SubscribeUpdate>[0]) {
	return new SubscribeUpdate({ ...props, maxDelay: TEST_MAX_DELAY_MS });
}

// A lite-07 update that keeps its ranges, which edits none of them.
function keep(version: Version) {
	return hasRanges(version) ? { ranges: [] } : {};
}

// A lite-07 update restating its span retires the range it replaces, the one with Range ID `id`.
function restate(version: Version, id = 0n) {
	return hasRanges(version) ? { remove: [id] } : {};
}

// A lite-07 live join, which takes every group still within `max` milliseconds of the live edge.
function within(max: number): WireRange {
	return { start: liveAnchor(max) };
}

test.each([Version.DRAFT_01, Version.DRAFT_03, Version.DRAFT_06])(
	"an initial announcement write failure disposes its listener in version %s",
	async (version) => {
		const pair = createMockTransportPair(ALPN_05);
		const origin = new OriginProducer();
		const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
		const broadcast = publish(origin, Path.from("static"));
		await Promise.resolve();
		const failure = new Error("peer stopped receiving announcements");
		const stream = new Stream({
			version: version,
			readable: new ReadableStream<Uint8Array>(),
			writable: new WritableStream<Uint8Array>({
				write() {
					throw failure;
				},
			}),
		});
		const changed = Signal.prototype.changed;
		const disposed = mock(() => {});
		const registration = spyOn(Signal.prototype, "changed").mockImplementationOnce(function (
			this: Signal<unknown>,
			fn?: (value: unknown) => void,
		) {
			const original = changed.bind(this);
			if (!fn) return original();
			const dispose = original(fn);
			return () => {
				dispose();
				disposed();
			};
		} as typeof changed);
		try {
			await expect(publisher.runAnnounce(new AnnounceRequest(Path.empty()), stream)).rejects.toThrow(
				failure.message,
			);
			expect(registration).toHaveBeenCalledTimes(1);
			expect(disposed).toHaveBeenCalledTimes(1);
		} finally {
			registration.mockRestore();
			publisher.close();
			broadcast.close();
			origin.close();
			stream.close();
			pair.client.close();
			pair.server.close();
		}
	},
);

test.each([
	[Version.DRAFT_05, false],
	[Version.DRAFT_06, true],
])("a re-price goes out only where the wire carries cost (version %s)", async (version, sent) => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN_05);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const broadcastRoute = origin.route(Path.from("cam"), { cost: 7n });
	const broadcast = broadcastRoute.broadcast;

	const written: Uint8Array[] = [];
	const stream = new Stream({
		version: version,
		readable: new ReadableStream<Uint8Array>(),
		writable: new WritableStream<Uint8Array>({
			write(chunk) {
				written.push(chunk);
			},
		}),
	});
	const settle = () => clock.advance(Duration.ZERO);
	const running = publisher.runAnnounce(new AnnounceRequest(Path.empty()), stream);
	await settle();
	const initial = written.length;
	expect(initial).toBeGreaterThan(0);

	broadcastRoute.setCost(9n);
	await settle();
	expect(written.length > initial).toBe(sent);

	stream.close();
	await running;
	publisher.close();
	broadcast.close();
	origin.close();
	pair.client.close();
	pair.server.close();
});

test.each([Version.DRAFT_06])("a republish restarts the advertisement (version %s)", async (version) => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN_05);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const old = publish(origin, Path.from("cam"));

	const written: Uint8Array[] = [];
	const stream = new Stream({
		version: version,
		readable: new ReadableStream<Uint8Array>(),
		writable: new WritableStream<Uint8Array>({
			write(chunk) {
				written.push(new Uint8Array(chunk));
			},
		}),
	});
	const settle = () => clock.advance(Duration.ZERO);
	const running = publisher.runAnnounce(new AnnounceRequest(Path.empty()), stream);
	await settle();
	const initial = written.length;

	// Another broadcast at the path, without an identity: another identity.
	const republished = publish(origin, Path.from("cam"));
	await settle();
	const bytes = Uint8Array.from(written.slice(initial).flatMap((chunk) => [...chunk]));
	const reader = new Reader(undefined, bytes, version);
	const messages: AnnounceBroadcast[] = [];
	while (!(await reader.done())) messages.push(await decodeAnnounceBroadcast(reader, version));
	expect(messages).toMatchObject([
		{ status: "endedId", id: 0n },
		{ status: "active", suffix: "cam" },
	]);

	stream.close();
	await running;
	publisher.close();
	republished.close();
	old.close();
	origin.close();
	pair.client.close();
	pair.server.close();
});

// Delivers `sequences` in the given order, finishes the track, and
// returns the SUBSCRIBE_END the publisher put on the wire.
async function subscribeEnd(keys: number[], version: Version = Version.DRAFT_05): Promise<SubscribeEnd> {
	using clock = manual();
	const pair = createMockTransportPair(version === Version.DRAFT_07 ? ALPN_07 : ALPN_05);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());

	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const client = await Stream.open(pair.client, { version });
	const server = await Stream.accept(pair.server, version);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	const msg = new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0 });
	void publisher.runSubscribe(msg, server);

	// Finish the track only once it's being served, so the publisher observes a live
	// track ending rather than resolving a subscribe against an already-closed one.
	for (const key of keys) {
		const group = hooks.createEmpty(track, BigInt(key));
		group.writeFrame(textFrame("hello", Timestamp.fromMillis(key)));
		group.finish();

		// Let the publisher drain this group before the next, so arrival order is the
		// order given rather than whatever the cache hands over in one batch. A group that
		// arrives late opens no stream at all, so there is nothing firmer to wait on.
		await clock.advance(Duration.ZERO);
	}
	track.finish();
	track.close();

	try {
		for (;;) {
			const resp = await decodeSubscribeResponse(client.reader, version);
			if ("end" in resp) return resp.end;
		}
	} finally {
		publisher.close();
		client.close();
	}
}

// Wait for the publisher to start serving the next group.
//
// The peer end of the stream arrives while the publisher is still opening it, so that alone
// says nothing about the ranking. Its first byte does: the header is written only after the
// group has joined the subscription's ranking.
async function servingNextGroup(opened: ReadableStreamDefaultReader<ReadableStream<Uint8Array>>) {
	const next = await opened.read();
	if (next.done) throw new Error("publisher never opened the group stream");

	const reader = next.value.getReader();
	if ((await reader.read()).done) throw new Error("publisher never wrote the group header");
	reader.releaseLock();
}

// Serves `sequences` under the given subscription, optionally raising its priority via
// SUBSCRIBE_UPDATE after the first group, and returns the send order of each group stream in
// the order the publisher opened them.
//
// Every group is left open, so all of their streams are in flight and ranked against each
// other. A group that finished would leave the ranking, which is the point of it.
async function groupSendOrders(options: {
	priority: number;
	keys: number[];
	update?: number;
	publisher?: number;
	version?: Version;
}) {
	const { priority, keys: sequences, update, version = Version.DRAFT_05 } = options;
	const groups: GroupProducer[] = [];
	const pair = createMockTransportPair(ALPN_05);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());

	const broadcast = publish(origin, Path.from("test"));
	const track = defined(
		broadcast.createTrack("video", {
			timescale: Timescale.MILLI,
			priority: options.publisher,
			maxAge: null,
		}),
	);

	const client = await Stream.open(pair.client, { version });
	const server = await Stream.accept(pair.server, version);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	const msg = replaySubscribe({
		id: 0n,
		broadcast: Path.from("test"),
		track: "video",
		priority,
	});
	void publisher.runSubscribe(msg, server);

	// The peer end of each group stream, which arrives as the publisher opens it.
	const opened = pair.client.incomingUnidirectionalStreams.getReader();

	try {
		for (const [index, key] of sequences.entries()) {
			if (index === 1 && update !== undefined) {
				await replayUpdate({ priority: update, ...keep(version) }).encode(client.writer, version);
				// Wait for the publisher to apply it, rather than assuming it beat the next group.
				while (topPolicy(track.subscription.peek())?.priority !== update) await track.subscription.changed();
			}

			const group = hooks.createEmpty(track, BigInt(key));
			groups.push(group);
			group.writeFrame(textFrame("hello", Timestamp.fromMillis(Number(key))));

			// One stream per group, in the order given: wait for this one before queuing the next.
			await servingNextGroup(opened);
		}

		return pair.server.sendStreams.uni.map((stream) => {
			if (stream.sendOrder === undefined) throw new Error("group stream opened without a send order");
			return stream.sendOrder;
		});
	} finally {
		opened.releaseLock();
		for (const group of groups) group.finish();
		publisher.close();
		client.close();
	}
}

// Without a send order every group stream ranks the same, so the transport round-robins them
// and a stalled low-priority track steals bandwidth from the one the subscriber asked for.
// Live playback wants the newest group, so it is the one at position 0.
test("lite draft-05: group streams are ranked newest-first", async () => {
	const orders = await groupSendOrders({ priority: 7, keys: [0, 1, 2] });
	expect(orders).toEqual([
		sendOrder({ priority: 7, position: 2 }),
		sendOrder({ priority: 7, position: 1 }),
		sendOrder({ priority: 7, position: 0 }),
	]);

	expect(orders[2]).toBeGreaterThan(orders[1]);
});

// Two tracks the subscriber values equally each get their next group out, whatever their group
// numbering: ranking by sequence would let the one with larger numbers starve the other.
test("lite draft-05: equal priorities tie regardless of group numbering", async () => {
	const [fresh, ongoing] = await Promise.all([
		groupSendOrders({ priority: 7, keys: [0, 1] }),
		groupSendOrders({ priority: 7, keys: [900_000, 900_001] }),
	]);

	expect(fresh).toEqual(ongoing);
});

// The track's publisher priority breaks ties on every draft, as in Rust, including the drafts
// before lite-05 that acknowledge with SUBSCRIBE_OK instead of TRACK_INFO.
test.each([Version.DRAFT_03, Version.DRAFT_05])("lite %s: the publisher priority ranks each group", async (version) => {
	const orders = await groupSendOrders({ priority: 7, publisher: 5, keys: [0], version });
	expect(orders).toEqual([sendOrder({ priority: 7, publisher: 5 })]);
});

// SUBSCRIBE_UPDATE re-ranks the subscription, so every group it is serving picks up the new
// priority, including one opened after the update landed.
test("lite draft-05: a subscribe update re-ranks the whole subscription", async () => {
	const orders = await groupSendOrders({ priority: 1, keys: [0, 1], update: 9 });
	expect(orders).toEqual([sendOrder({ priority: 9, position: 1 }), sendOrder({ priority: 9, position: 0 })]);
});

// Opening a stream can block on transport capacity, and a subscription listener only sees
// later changes, so an update landing in that window would otherwise be lost until the next one.
test("lite draft-05: a subscribe update during the stream open still ranks the group", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN_05);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_05, randomHop(), origin.consume());

	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	// Hold the group's stream open call until the test releases it.
	let release: () => void = () => {};
	const opening = new Promise<void>((resolve) => {
		release = resolve;
	});
	const open = pair.server.createUnidirectionalStream.bind(pair.server);
	pair.server.createUnidirectionalStream = async (options) => {
		await opening;
		return open(options);
	};

	const client = await Stream.open(pair.client, { version: Version.DRAFT_05 });
	const server = await Stream.accept(pair.server, Version.DRAFT_05);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	const msg = replaySubscribe({
		id: 0n,
		broadcast: Path.from("test"),
		track: "video",
		priority: 1,
	});
	void publisher.runSubscribe(msg, server);

	const group = hooks.createEmpty(track, 4n);
	group.writeFrame(textFrame("hello"));

	try {
		// The publisher is now parked inside the open, having already read priority 1.
		await replayUpdate({ priority: 9 }).encode(client.writer, Version.DRAFT_05);
		while (topPolicy(track.subscription.peek())?.priority !== 9) await track.subscription.changed();

		release();
		const opened = pair.client.incomingUnidirectionalStreams.getReader();
		if ((await opened.read()).done) throw new Error("publisher never opened the group stream");
		opened.releaseLock();

		await clock.advance(Duration.ZERO);

		expect(pair.server.sendStreams.uni[0]?.sendOrder).toBe(sendOrder({ priority: 9 }));
	} finally {
		group.finish();
		publisher.close();
		client.close();
	}
});

// A stalled track piles up open groups, and the signals leak guard throws at 100 subscribers
// on one signal, so the subscription is ranked by a single listener rather than one per group.
test("lite draft-05: many concurrent groups share one subscription listener", async () => {
	using clock = manual();
	const count = 120;
	const pair = createMockTransportPair(ALPN_05);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_05, randomHop(), origin.consume());

	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));

	const client = await Stream.open(pair.client, { version: Version.DRAFT_05 });
	const server = await Stream.accept(pair.server, Version.DRAFT_05);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	const msg = replaySubscribe({
		id: 0n,
		broadcast: Path.from("test"),
		track: "video",
		priority: 1,
	});
	void publisher.runSubscribe(msg, server);

	// Leave every group open, so all of their streams are in flight at once.
	const groups: GroupProducer[] = [];
	const opened = pair.client.incomingUnidirectionalStreams.getReader();

	try {
		for (let key = 0n; key < BigInt(count); key++) {
			const group = hooks.createEmpty(track, key);
			groups.push(group);
			group.writeFrame(textFrame("hello", Timestamp.fromMillis(Number(key))));
			await servingNextGroup(opened);
		}
		opened.releaseLock();

		expect(pair.server.sendStreams.uni.length).toBe(count);

		await replayUpdate({ priority: 9 }).encode(client.writer, Version.DRAFT_05);
		while (topPolicy(track.subscription.peek())?.priority !== 9) await track.subscription.changed();

		// Newest-first, so the last group opened is at position 0 and the first is at the back.
		const expected = groups.map((group) => sendOrder({ priority: 9, position: count - 1 - Number(group.start) }));
		await clock.advance(Duration.ZERO);

		expect(pair.server.sendStreams.uni.map((stream) => stream.sendOrder)).toEqual(expected);
	} finally {
		for (const group of groups) group.finish();
		publisher.close();
		client.close();
	}
});

// Replays `rs/moq-net/fixtures/stamps.json`, which moq-net replays too: lite-05/06 stamp a
// scale-less frame at 0, never a clock or its key, and its Group Stream matches byte for byte in
// both languages.
const STAMPS = (await Bun.file(new URL("../../../../rs/moq-net/fixtures/stamps.json", import.meta.url)).json()) as {
	name: string;
	version: string;
	start: number;
	payloads: string[];
	hex: string;
}[];

test.each(STAMPS.map((stamp) => [stamp.name, stamp] as const))("%s", async (_name, stamp) => {
	using clock = manual();
	const version = defined([Version.DRAFT_05, Version.DRAFT_06].find((v) => versionName(v) === stamp.version));
	const pair = createMockTransportPair(stamp.version);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", {}));

	const client = await Stream.open(pair.client, { version });
	const server = await Stream.accept(pair.server, version);
	if (!server) throw new Error("publisher never accepted the subscribe stream");
	void publisher.runSubscribe(
		new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0 }),
		server,
	);

	const start = BigInt(stamp.start);
	const group = hooks.createEmpty(track, start);
	for (const payload of stamp.payloads) group.writeFrame(textFrame(payload, Timestamp.unscaled(start)));
	group.finish();
	await clock.advance(Duration.ZERO);

	const opened = pair.client.incomingUnidirectionalStreams.getReader();
	try {
		const next = await opened.read();
		if (next.done) throw new Error("publisher never opened the group stream");
		const bytes = await new Response(next.value).arrayBuffer();
		expect(Buffer.from(bytes).toString("hex")).toBe(stamp.hex);
	} finally {
		await opened.cancel();
		publisher.close();
		client.close();
		broadcast.close();
		origin.close();
	}
});

// How long a served-subscription test waits on its manual clock for the next group stream
// before calling the publisher idle.
const IDLE_MS = Duration.millis(500);

// One macrotask turn, which drains every microtask queued behind it. Signal notifications
// are coalesced per microtask, so this is what lets a just-written group reach the serving
// loop's armed `recvGroup` without a test guessing at a delay.
const flush = () => yieldNow();

// Wraps a writable so its writes park until `release()`, giving a test a window inside
// whatever the publisher is writing while its other loops keep running. `parked` settles on
// the first write attempt, held or not. Passing an error to `release` fails the held write
// instead, which is how a test drives the publisher's error teardown from a known point.
function gateWrites(target: WritableStream<Uint8Array>, hold: boolean) {
	const writer = target.getWriter();
	let released = Promise.withResolvers<void>();
	let parked = Promise.withResolvers<void>();
	if (!hold) released.resolve();

	const writable = new WritableStream<Uint8Array>({
		async write(chunk) {
			parked.resolve();
			await released.promise;
			await writer.write(chunk);
		},
		close: () => writer.close(),
		abort: (err) => writer.abort(err),
	});

	return {
		writable,
		get parked() {
			return parked.promise;
		},
		hold() {
			released = Promise.withResolvers<void>();
			parked = Promise.withResolvers<void>();
			return parked.promise;
		},
		release(err?: Error) {
			// A release may fail before the first write tries to await it.
			released.promise.catch(() => void 0);
			if (err) released.reject(err);
			else released.resolve();
		},
	};
}

/** How {@link reliableStreams} acknowledges and finishes, and the resets it logged. */
interface Reliable {
	/** Whether the peer acknowledges what a stream wrote. */
	acked: boolean;
	/** Whether a stream opened from now on delivers its FIN, rather than withholding it forever. */
	fin: boolean | Promise<void>;
	/** Every reset of a stream: the prefix it still delivers, if any, and its code. */
	resets: { offset?: number; code?: number }[];
	/** Whether the peer negotiated RESET_STREAM_AT, so a reset keeps its prefix for the reader. */
	reliableReset: boolean;
}

/**
 * Make `quic`'s uni streams behave like a qmux session's: each reports acknowledging
 * what it wrote as `state.acked` says, and can reset while still delivering a prefix.
 */
function reliableStreams(quic: MockTransport, state: Reliable) {
	const create = quic.createUnidirectionalStream.bind(quic);
	quic.createUnidirectionalStream = async (options) => {
		const inner = (await create(options)).getWriter();
		const fin = state.fin;
		let written = 0;
		let controller!: WritableStreamDefaultController;
		const reset = (offset: number | undefined, reason: unknown) => {
			const { streamErrorCode: code } = reason as { streamErrorCode?: number };
			state.resets.push(offset === undefined ? { code } : { offset, code });
			void inner.abort(reason);
		};
		const stream = new WritableStream<Uint8Array>({
			start(c) {
				controller = c;
				c.signal.addEventListener("abort", () => reset(undefined, c.signal.reason));
			},
			async write(chunk) {
				await inner.write(chunk);
				written += chunk.byteLength;
			},
			async close() {
				if (fin === false) return new Promise<void>(() => undefined);
				if (fin !== true) await fin;
				await inner.close();
			},
		});
		// The peer's stop fails the stream, as on a real transport.
		inner.closed.catch((err: unknown) => controller.error(err));
		return Object.assign(stream, {
			getStats: async () => ({ bytesAcknowledged: state.acked ? written : 0 }),
			reliableReset: state.reliableReset,
			resetAt(offset: number, reason: unknown) {
				reset(offset, reason);
				controller.error(reason);
			},
		});
	};
}

/** The bytes of group `key`'s stream before its first frame: the stream type and GROUP header. */
async function headerSize(version: Version, key: bigint): Promise<number> {
	const header = await Writer.collect(version, async (w) => {
		await w.u53(0);
		await new GroupMessage({ subscribe: 0n, key, frameStart: 0 }).encode(w, version);
	});
	return header.byteLength;
}

// Opens a served subscription and returns the machinery to write groups and observe
// which of them the publisher put on the wire (each group gets its own uni stream).
//
// `gated` holds the publisher's subscribe-stream writes until `release()`, parking the
// serving loop mid-iteration so a test can drive the concurrent SUBSCRIBE_UPDATE loop
// against a group the loop is already holding.
async function servedSubscription(
	options: {
		ranges?: Subscribe["ranges"];
		startGroup?: bigint;
		startFrame?: number;
		endGroup?: bigint;
		endFrame?: number;
		gated?: boolean;
		maxAge?: Duration;
		// Frame payloads written into every served group. Frame bounds need draft-06.
		frames?: string[];
		version?: Version;
		maxDatagramSize?: number;
		// Answer the subscription with a front's broadcast, as an application forwarding a
		// routed one does, so the track reads through the front's serving route. `"nested"` serves
		// that front from another front, so its route copy is a front's track too.
		routed?: boolean | "nested";
		// Groups the track holds before the SUBSCRIBE arrives, stamped by sequence.
		prefill?: bigint[];
		// How many starts each prefilled group spans, ending where the next begins.
		span?: bigint;
		// Runs the track's source gave up before the SUBSCRIBE arrives, as a relay's copy records.
		dropped?: [bigint, bigint][];
		// Runs the track's source gave up before the SUBSCRIBE arrives, each with its own verdict.
		givenUp?: DropRun[];
		// A newer largest group the track's source reported before the SUBSCRIBE arrives.
		reported?: bigint;
		// Make the track a copy received from upstream before the SUBSCRIBE arrives, whose own feed
		// starts at `start`, or whose upstream START is still pending without one.
		received?: { start?: bigint };
		// Have that copy learn from its upstream which group is the oldest, as a lite-07 one does.
		awaitsEdge?: boolean;
		// Leave the track unresolved until `accept`, as an on-demand track the SUBSCRIBE beats.
		pending?: boolean;
		// The `Subscriber Max Age` as decoded, in place of the scheduling tests' wide one.
		maxDelay?: number | null;
		// Give each group stream acknowledgements and a reset that still delivers a prefix, as a
		// qmux one has, which `reliable` on the result controls and logs. `"plain"` is a qmux peer
		// without RESET_STREAM_AT, whose resets may lose the prefix.
		reliable?: boolean | "plain";
		// Ask for each frame's header alone (lite-07 `Meta`), which `servedGroup` then reads.
		meta?: boolean;
		// The track's compression, none when unset.
		compression?: "deflate";
	} = {},
) {
	const version = options.version ?? Version.DRAFT_05;
	const frames = options.frames ?? ["hello"];
	const pair = createMockTransportPair(version === Version.DRAFT_06 ? ALPN_06 : ALPN_05);
	const reliable: Reliable = { acked: true, fin: true, resets: [], reliableReset: options.reliable !== "plain" };
	if (options.reliable) reliableStreams(pair.server, reliable);
	if (options.maxDatagramSize !== undefined)
		Object.defineProperty(pair.server.datagrams, "maxDatagramSize", { value: options.maxDatagramSize });
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());

	let broadcast: BroadcastProducer;
	let routed: { front: Front; dynamic: { close(): void } } | undefined;
	if (options.routed) {
		broadcast = new BroadcastProducer();
		const front = new Front();
		if (options.routed === "nested") {
			const inner = new Front();
			inner.serve(broadcast.consume());
			front.serve(inner.consumer);
		} else front.serve(broadcast.consume());
		const dynamic = origin.claim(Path.from("test"));
		void (async () => {
			for await (const request of dynamic.requested()) request.serve(front.consumer);
		})();
		routed = { front, dynamic };
	} else {
		broadcast = publish(origin, Path.from("test"));
	}
	// Unset is no publisher limit: these fixtures serve superseded groups.
	const info = {
		timescale: Timescale.MILLI,
		maxAge: options.maxAge ?? null,
		compression: options.compression,
	};
	let track = options.pending ? undefined : defined(broadcast.createTrack("video", info));
	if (options.received && track) hooks.receiveTrack(track);
	if (options.awaitsEdge && track) hooks.awaitEdge(track);
	for (const key of options.prefill ?? []) {
		if (!track) throw new Error("a pending track holds nothing to prefill");
		const group = hooks.createEmpty(track, key);
		for (const frame of frames) group.writeFrame(textFrame(frame, Timestamp.fromMillis(Number(key))));
		if (options.span === undefined) group.finish();
		else group.finishAt(key + options.span);
	}
	for (const { start, end, ...hole } of options.givenUp ?? []) {
		if (!track) throw new Error("a pending track holds nothing to give up");
		if (hole.reason === "skip") hooks.skipTrackGroups(track, start, end);
		else hooks.dropTrackGroups(track, start, end, hole);
	}
	for (const [start, end] of options.dropped ?? []) {
		if (!track) throw new Error("a pending track holds nothing to drop");
		hooks.dropTrackGroups(track, start, end, { reason: "drop" });
	}
	if (options.received && track) {
		const start = options.received.start;
		hooks.startTrack(track, start === undefined ? { requested: 0n } : { start });
	}
	if (options.reported !== undefined) {
		if (!track) throw new Error("a pending track has no source to report");
		hooks.reportedGroup(track, options.reported);
	}
	// Pulled before the SUBSCRIBE arrives: a broadcast nobody pulls refuses an unknown track.
	const request = options.pending ? wireOf(broadcast).requested() : undefined;

	const client = await Stream.open(pair.client, { version: version });

	// Accept by hand rather than via Stream.accept, so the gate sits between the publisher
	// and the wire.
	const incoming = pair.server.incomingBidirectionalStreams.getReader();
	const accepted = await incoming.read();
	incoming.releaseLock();
	if (accepted.done) throw new Error("publisher never accepted the subscribe stream");

	const gate = gateWrites(accepted.value.writable, options.gated ?? false);
	const server = new Stream({ readable: accepted.value.readable, writable: gate.writable, version: version });

	const msg = replaySubscribe({
		id: 0n,
		broadcast: Path.from("test"),
		track: "video",
		priority: 0,
		startGroup: options.startGroup,
		startFrame: options.startFrame,
		endGroup: options.endGroup,
		endFrame: options.endFrame,
	});
	// Kept so a test can wait for the whole subscription to unwind, decoder included, rather
	// than only for what reached the wire. It reports failures by tearing down, never by
	// rejecting.
	msg.ranges = options.ranges;
	msg.meta = options.meta ?? false;
	if (options.maxDelay !== undefined) msg.maxDelay = options.maxDelay;
	const serving = publisher.runSubscribe(msg, server);

	const opened = pair.client.incomingUnidirectionalStreams.getReader();

	const resolved = () => {
		if (!track) throw new Error("the track is still pending");
		return track;
	};

	return {
		client,
		reliable,
		// The publisher's end of the session.
		quic: pair.server,
		datagrams: pair.client.datagrams.readable,
		get track() {
			return resolved();
		},
		serving,
		parked: gate.parked,
		hold: gate.hold,
		release: gate.release,
		// Resolve a pending track with the publisher's request for it, answering with `held`
		// and, when `reported`, an upstream's report of a newer largest group. `prepare` sees the track first.
		async accept(held: bigint[] = [], reported?: bigint, prepare?: (track: Track.Producer) => void) {
			const pulled = await request;
			if (!pulled) throw new Error("the publisher never requested the track");
			const staged = hooks.stageRequest(pulled, info);
			prepare?.(staged.producer);
			if (reported !== undefined) hooks.reportedGroup(staged.producer, reported);
			for (const key of held) {
				const group = hooks.createEmpty(staged.producer, key);
				for (const frame of frames) group.writeFrame(textFrame(frame, Timestamp.fromMillis(Number(key))));
				group.finish();
			}
			track = staged.commit();
		},
		// Stamped by sequence, so a group served out of order still starts in order.
		serve(key: bigint) {
			const group = hooks.createEmpty(resolved(), key);
			for (const frame of frames) group.writeFrame(textFrame(frame, Timestamp.fromMillis(Number(key))));
			group.finish();
		},
		// Makes the next group stream withhold its FIN from the client, the way a stream the
		// browser never finishes sending looks, unless `fin`; resolves with the reason the
		// publisher resets it.
		stall(fin = false): Promise<unknown> {
			const open = pair.server.createUnidirectionalStream.bind(pair.server);
			return new Promise((resolve) => {
				pair.server.createUnidirectionalStream = async (options) => {
					pair.server.createUnidirectionalStream = open;
					const writer = (await open(options)).getWriter();
					return new WritableStream<Uint8Array>({
						start(controller) {
							// A WebTransport send stream resets on the controller's signal; the
							// sink's abort would wait for the close that never settles.
							controller.signal.addEventListener("abort", () => {
								resolve(controller.signal.reason);
								void writer.abort(controller.signal.reason);
							});
						},
						write: (chunk) => writer.write(chunk),
						close: () => (fin ? writer.close() : new Promise(() => undefined)),
					});
				};
			});
		},
		// The sequence of the next group stream the publisher opened, from its header alone,
		// for a stream whose end never comes.
		async servedHeader(): Promise<bigint | undefined> {
			const next = await opened.read();
			if (next.done) return undefined;
			const reader = new Reader(next.value, undefined, version);
			await reader.u53(); // stream type
			return (await GroupMessage.decode(reader, version)).key;
		},
		// Whether the publisher opens another group stream before `clock` passes IDLE_MS. The
		// read stays queued, so it takes the next stream: call this last.
		opensGroup(clock: Manual): Promise<boolean> {
			return settlesWithin(opened.read(), clock, IDLE_MS);
		},
		// The next group stream the publisher opened, drained, or undefined once the session ends.
		async servedGroup(): Promise<Served | undefined> {
			const next = await opened.read();
			return next.done ? undefined : readServed(next.value, version, options.meta);
		},
		// The plain sizes a lite-07 metadata Group Stream declared before it ended or reset, and its reset
		// error, if any, for a stream the publisher gives up on mid-group.
		async servedMetaSizes(): Promise<{ sizes: number[]; reset?: unknown }> {
			const next = await opened.read();
			if (next.done) throw new Error("the publisher opened no group stream");
			const reader = new Reader(next.value, undefined, version);
			const sizes: number[] = [];
			try {
				await reader.u53(); // stream type
				const header = await GroupMessage.decode(reader, version);
				let implicit = header.frameStart === 0;
				while (!(await reader.done())) {
					const size = (await reader.u53()) - 1;
					if (size === -1) {
						await reader.u62();
						continue;
					}
					if (!implicit) await reader.u62();
					implicit = false;
					sizes.push(size);
				}
				return { sizes };
			} catch (reset: unknown) {
				return { sizes, reset };
			}
		},
		// Stop the next group stream the publisher opened with `code`, before reading any of it,
		// as a subscriber that discards a stream unread does.
		async stopServed(code: number): Promise<void> {
			const next = await opened.read();
			if (next.done) throw new Error("the publisher opened no group stream");
			await next.value.cancel({ source: "stream", streamErrorCode: code });
		},
		// Stop the next group stream the publisher opened with `code` once its header arrived, as a
		// subscriber that wants none of the group it names does.
		async stopAfterHeader(code: number): Promise<bigint> {
			const next = await opened.read();
			if (next.done) throw new Error("the publisher opened no group stream");
			const reader = new Reader(next.value, undefined, version);
			await reader.u53(); // stream type
			const key = (await GroupMessage.decode(reader, version)).key;
			// The publisher holds the header once its write resolves.
			await flush();
			reader.stop(code);
			return key;
		},
		// The sequence alone, for tests that only care which groups reached the wire.
		async servedSequence(): Promise<bigint | undefined> {
			return (await this.servedGroup())?.key;
		},
		async close() {
			// Settles any pending read as well as dropping the stream.
			await opened.cancel();
			publisher.close();
			client.close();
			routed?.dynamic.close();
			routed?.front.consumer.close();
		},
	};
}

// A lite-07 publisher retains the starts it delivered when ranges move away and back.
test("lite-07 does not reopen delivered group streams after range moves", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		prefill: [0n, 3n, 6n, 9n, 12n],
		ranges: [{ start: undefined }],
	});
	const served = collectServed(sub);
	try {
		await settle();
		await replayUpdate({
			priority: 0,
			remove: [0n],
			ranges: [{ start: { absolute: 13n } }],
		}).encode(sub.client.writer, version);
		await replayUpdate({
			priority: 0,
			ranges: [{ start: { absolute: 10n } }],
		}).encode(sub.client.writer, version);
		await replayUpdate({
			priority: 0,
			ranges: [{ start: undefined }],
		}).encode(sub.client.writer, version);
		await replayUpdate({
			priority: 0,
			remove: [1n, 2n],
		}).encode(sub.client.writer, version);
		await settle();
		expect(served.toSorted((a, b) => Number(a - b))).toEqual([0n, 3n, 6n, 9n, 12n]);
		expect(new Set(served).size).toBe(served.length);
	} finally {
		await sub.close();
	}
});

// Delivered starts are never named again when a subscriber narrows and widens its range.
test("lite-07 does not drop delivered starts after range moves", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		prefill: [0n, 1n, 3n, 5n],
		ranges: [{ start: { absolute: 1n }, end: { absolute: 6n } }],
	});
	try {
		for (let i = 0; i < 3; i++) await sub.servedSequence();
		await replayUpdate({
			priority: 0,
			remove: [0n],
			ranges: [{ start: { absolute: 5n }, end: { absolute: 6n } }],
		}).encode(sub.client.writer, version);
		await replayUpdate({
			priority: 0,
			ranges: [{ start: { absolute: 0n }, end: { absolute: 6n } }],
		}).encode(sub.client.writer, version);
		await settle();
		sub.track.finish();
		sub.client.writer.close();
		const drops: [bigint, bigint][] = [];
		for (;;) {
			const response = await decodeSubscribeResponseMaybe(sub.client.reader, version);
			if (!response) break;
			if ("drop" in response) drops.push([response.drop.start, response.drop.end]);
		}
		expect(drops.some(([start, end]) => [1n, 3n].some((key) => start <= key && key < end))).toBe(false);
	} finally {
		await sub.close();
	}
});

// A FIN after the same sparse range swap closes as soon as the publisher learns that the two
// missing starts were skipped. The track remains live, so this catches a Subscribe Stream that
// still waits on forgotten delivered history.
test("lite-07 closes after FIN once sparse gaps are skipped", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		prefill: [0n, 1n, 3n, 5n],
		ranges: [{ start: { absolute: 1n }, end: { absolute: 6n } }],
	});
	try {
		for (let i = 0; i < 3; i++) await sub.servedSequence();
		await replayUpdate({
			priority: 0,
			remove: [0n],
			ranges: [{ start: { absolute: 5n }, end: { absolute: 6n } }],
		}).encode(sub.client.writer, version);
		await replayUpdate({
			priority: 0,
			ranges: [{ start: { absolute: 0n }, end: { absolute: 6n } }],
		}).encode(sub.client.writer, version);
		await settle();
		await sub.client.writer.close();
		hooks.skipTrackGroups(sub.track, 2n, 3n);
		hooks.skipTrackGroups(sub.track, 4n, 5n);
		await expect(sub.serving).resolves.toBeUndefined();
	} finally {
		await sub.close();
	}
});

// SUBSCRIBE_START tells the subscriber where each range's start landed, which a live join or time
// start leaves it no way to work out from the groups it receives. Mirrors the Rust
// `lite07_start_names_each_resolved_range_start`.
test("lite-07 SUBSCRIBE_START names each resolved range start", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		prefill: [0n, 1n, 2n, 3n, 4n],
		maxAge: Duration.millis(3_600_000),
		ranges: [
			// At the latest group, at 4 ms.
			{ start: liveAnchor(0) },
			// Group 1 starts at 1 ms.
			{ start: { time: 1n }, end: { absolute: 2n } },
			// Empty, so it starts nowhere.
			{ start: { absolute: 3n }, end: { absolute: 3n } },
			// Empty only once its join resolves to group 4.
			{ start: liveAnchor(0), end: { absolute: 2n } },
			// Back to the oldest group, though its max age expired it.
			{ start: liveAnchor(1) },
		],
	});
	try {
		// Each range answered on its own, in Range ID order.
		const starts: [bigint, bigint | undefined][] = [];
		while (starts.length < 5) {
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if ("start" in resp) starts.push([resp.start.id, resp.start.start]);
		}
		expect(starts).toEqual([
			[0n, 4n],
			[1n, 1n],
			[2n, undefined],
			[3n, undefined],
			[4n, 0n],
		]);
	} finally {
		await sub.close();
	}
});

test("one write for GROUP and one per small frame, keeping large payloads separate", async () => {
	const frames = ["hello", "a".repeat(2 * 1024), "b".repeat(2 * 1024 + 1)];
	const sub = await servedSubscription({ version: Version.DRAFT_06, startGroup: 0n, frames });
	const writes: Uint8Array[] = [];
	const open = sub.quic.createUnidirectionalStream.bind(sub.quic);
	sub.quic.createUnidirectionalStream = async (options) => {
		const inner = (await open(options)).getWriter();
		return new WritableStream<Uint8Array>({
			write(chunk) {
				writes.push(chunk.slice());
				return inner.write(chunk);
			},
			close: () => inner.close(),
			abort: (reason) => inner.abort(reason),
		});
	};
	try {
		sub.serve(0n);
		expect((await sub.servedGroup())?.payloads).toEqual(frames);
		expect(writes).toHaveLength(5);
		expect(writes[0].length).toBe(await headerSize(Version.DRAFT_06, 0n));
		expect(writes[4].length).toBe(2 * 1024 + 1);
	} finally {
		await sub.close();
	}
});

// A group whose stream the session reset to make room is a final drop on every version over a
// browser's WebTransport, whose reset may lose the header: the publisher names it in SUBSCRIBE_DROP
// with TOO_FAR_BEHIND and opens no second stream for it.
test.each([
	{ name: "lite-06", version: Version.DRAFT_06 },
	{ name: "lite-07", version: Version.DRAFT_07 },
])("$name drops a group reset to make room", async ({ version }) => {
	const sub = await servedSubscription({ version, startGroup: 0n });
	try {
		const group = hooks.createEmpty(sub.track, 0n);
		group.writeFrame(textFrame("a", Timestamp.fromMillis(0)));
		expect(await sub.servedHeader()).toBe(0n);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);

		// Unfinished, so its stream is still open when the session resets it to make room.
		const [open] = lines(sub.quic).streams.list();
		if (!open) throw new Error("the group stream is not open");
		open.preempt();
		group.writeFrame(textFrame("b", Timestamp.fromMillis(1)));
		group.finish();

		const resp = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("drop" in resp)) throw new Error("expected SUBSCRIBE_DROP");
		expect([resp.drop.start, resp.drop.end]).toEqual([0n, 1n]);
		// Responses arrive in order, and nothing serves the group again.
		sub.track.finish();
		const after = await decodeSubscribeResponse(sub.client.reader, version);
		expect(Object.keys(after)).toEqual(["end"]);
		expect(lines(sub.quic).streams.list()).toEqual([]);
	} finally {
		await sub.close();
	}
});

// A range an update adds learns where it starts from SUBSCRIBE_START, and keeps that start however
// many later updates leave it live, rather than joining again from a newer live edge.
test("lite-07 SUBSCRIBE_START reports an added range's start, which later updates keep", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		prefill: [0n, 1n, 2n, 3n, 4n],
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { absolute: 0n }, end: { absolute: 1n } }],
	});
	const next = async () => {
		for (;;) {
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if ("start" in resp) return resp.start;
		}
	};
	try {
		const start = await next();
		expect([start.id, start.start]).toEqual([0n, 0n]);

		// A live join at the latest group, at 4 ms, which takes Range ID 1.
		await replayUpdate({ priority: 0, ranges: [{ start: liveAnchor(0) }] }).encode(sub.client.writer, version);
		const started = await next();
		expect([started.id, started.start]).toEqual([1n, 4n]);

		// Newer groups arrive, and another update leaves the range live: it still starts at 4. The
		// added range starts at time 9, which the live group 7 contains.
		for (const key of [5n, 6n, 7n]) sub.serve(key);
		await replayUpdate({ priority: 0, ranges: [{ start: { time: 9n } }] }).encode(sub.client.writer, version);
		const pinned = await next();
		expect([pinned.id, pinned.start]).toEqual([2n, 7n]);
		// The join stays a live join, placed by its Range ID: pinned to a time start, its groups would
		// turn from live ones that expire past its max into history.
		const ranges = sub.track.subscription.peek()?.ranges ?? [];
		expect(ranges).toContainEqual(LATEST);
		expect(ranges.some((range) => range.start === 4n)).toBe(false);
	} finally {
		await sub.close();
	}
});

test("lite-07 an initial range inside a whole span gets no start", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		ranges: [{ start: { absolute: 1100n }, end: { absolute: 1200n } }, { start: { absolute: 3000n } }],
	});
	try {
		const group = hooks.createEmpty(sub.track, 1000n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(1000)));
		group.finishAt(2000n);
		sub.serve(3000n);
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			start: { id: 0n, start: undefined },
		});
	} finally {
		await sub.close();
	}
});

// A range the SUBSCRIBE carries starting inside a whole group's span and reaching past it starts
// at the span's end, as when an update adds it (see "an added range starts where the source
// holds it"), never at a key no group starts at. Mirrors the Rust
// `lite07_a_carried_range_inside_a_span_starts_as_an_added_one_does`.
test("lite-07 an initial range across a whole span starts at its end", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		// The first range holds group 0, so delivery starts below the span.
		ranges: [
			{ start: { absolute: 0n }, end: { absolute: 1000n } },
			{ start: { absolute: 1100n }, end: { absolute: 3000n } },
			{ start: { absolute: 3000n } },
		],
	});
	try {
		for (const start of [0n, 1000n, 2000n]) {
			const group = hooks.createEmpty(sub.track, start);
			group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(start))));
			group.finishAt(start + 1000n);
		}
		sub.serve(3000n);
		for (;;) {
			const [id, start] = await nextStart(sub);
			if (id !== 1n) continue;
			expect(start).toBe(2000n);
			break;
		}
	} finally {
		await sub.close();
	}
});

async function nextStart(sub: Awaited<ReturnType<typeof servedSubscription>>) {
	for (;;) {
		const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_07);
		if ("start" in response) return [response.start.id, response.start.start];
	}
}

for (const fills of [false, true]) {
	test(`lite-07 drops alone start an added time range at its requested time (fills=${fills})`, async () => {
		const version = Version.DRAFT_07;
		const sub = await servedSubscription({ version, ranges: [{ start: { absolute: 0n } }] });
		try {
			hooks.dropTrackGroups(sub.track, 0n, 2501n, { reason: "drop" });
			expect(await nextStart(sub)).toEqual([0n, 0n]);
			using _requests = fills ? sub.track.requests() : undefined;
			await replayUpdate({ priority: 0, ranges: [{ start: { time: 2500n } }] }).encode(
				sub.client.writer,
				version,
			);
			expect(await nextStart(sub)).toEqual([1n, 2500n]);
		} finally {
			await sub.close();
		}
	});
}

// A range at the reserved key delivers no group and is answered with the live edge, and other ranges
// are served all the same, whether the SUBSCRIBE carried it or an update added it. Mirrors the Rust
// `lite07_a_range_at_the_reserved_key_is_answered_with_the_edge`.
test.each([true, false])("lite-07 answers a range at the reserved key with the edge (carried=%p)", async (carried) => {
	const version = Version.DRAFT_07;
	const reserved: WireRange = { start: { absolute: RESERVED } };
	const all: WireRange = { start: { absolute: 1n } };
	const sub = await servedSubscription({ version, prefill: [1n, 2n], ranges: carried ? [reserved, all] : [all] });
	try {
		const served = collectServed(sub);
		if (!carried) await replayUpdate({ priority: 0, ranges: [reserved] }).encode(sub.client.writer, version);
		const starts = new Map<bigint, SubscribeStart>();
		while (starts.size < 2) {
			const response = await decodeSubscribeResponse(sub.client.reader, version);
			if ("start" in response) starts.set(response.start.id, response.start);
		}
		const id = carried ? 0n : 1n;
		expect(starts.get(id)?.start).toBeUndefined();
		expect(starts.get(id)?.largest).toMatchObject({ position: { group: 2n } });
		expect(starts.get(1n - id)?.start).toBe(1n);
		await settle();
		expect(served.sort()).toEqual([1n, 2n]);
	} finally {
		await sub.close();
	}
});

// A range at the reserved key has no end, so a subscription to it alone stays open until the track
// ends. Mirrors the Rust `a_viewer_at_the_reserved_key_waits_for_the_end`.
test("lite-07 keeps a finished SUBSCRIBE at the reserved key open until the track ends", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, prefill: [1n], ranges: [{ start: { absolute: RESERVED } }] });
	try {
		const served = collectServed(sub);
		sub.client.writer.close();
		expect(await nextStart(sub)).toEqual([0n, undefined]);
		const { read, done } = readResponse(sub, version);
		await settle();
		expect(read.msg).toBeUndefined();
		sub.track.finish();
		expect(await done).toMatchObject({ end: { group: 2n } });
		expect(served).toEqual([]);
	} finally {
		await sub.close();
	}
});

// Begin delivery at 3000, then read each added range's START past the intervening dispositions.
async function historySubscription(routed = false) {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, routed, ranges: [{ start: { absolute: 3000n } }] });
	return {
		sub,
		span(start: bigint) {
			const group = hooks.createEmpty(sub.track, start);
			group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(start))));
			group.finishAt(start + 1000n);
		},
		async begin() {
			expect(await nextStart(sub)).toEqual([0n, 3000n]);
			expect(await sub.servedSequence()).toBe(3000n);
		},
		async add(start: bigint, end?: bigint) {
			const ranges = [{ start: { absolute: start }, end: end === undefined ? undefined : { absolute: end } }];
			await replayUpdate({ priority: 0, ranges }).encode(sub.client.writer, version);
			return nextStart(sub);
		},
	};
}

for (const routed of [false, true]) {
	test(`lite-07 an added range starts where the source holds it (routed=${routed})`, async () => {
		const { sub, span, begin, add } = await historySubscription(routed);
		try {
			for (const key of [0n, 1000n, 2000n, 3000n]) span(key);
			await begin();
			expect(await add(1100n, 1200n)).toEqual([1n, undefined]);
			expect(await add(0n, 3000n)).toEqual([2n, 0n]);
			const served = await Promise.all([sub.servedSequence(), sub.servedSequence(), sub.servedSequence()]);
			expect(served.sort()).toEqual([0n, 1000n, 2000n]);
			// Even after delivery lowered to zero, no group starts inside [1000, 2000).
			expect(await add(1100n, 1200n)).toEqual([3n, undefined]);
			expect(await add(1100n, 3000n)).toEqual([4n, 2000n]);
		} finally {
			await sub.close();
		}
	});
}

test("lite-07 an added range below delivery asks the source fill handler", async () => {
	using clock = manual();
	const { sub, begin, add } = await historySubscription();
	try {
		using requests = sub.track.requests();
		sub.serve(1000n);
		await clock.advance(DEFAULT_EXPIRY.add(DEFAULT_EXPIRY));
		sub.serve(2000n);
		sub.serve(3000n);
		expect(hooks.producerHoldsGroup(sub.track, 1000n)).toBe(false);
		await begin();
		const started = add(1000n, 3000n);
		await clock.advance(Duration.ZERO);
		expect(await started).toEqual([1n, 1000n]);
		for (;;) {
			using fill = defined(await requests.requestedFill());
			if (fill.start > 1000n || fill.end <= 1000n) continue;
			const group = defined(fill.accept(1000n));
			group.writeFrame(textFrame("hello", Timestamp.fromMillis(1000)));
			group.finish();
			break;
		}
		await clock.advance(Duration.ZERO);
		expect([await sub.servedSequence(), await sub.servedSequence()].sort()).toEqual([1000n, 2000n]);
	} finally {
		await sub.close();
	}
});

test("lite-07 an added range inside a span skips it on a fill handler source", async () => {
	const { sub, span, begin, add } = await historySubscription();
	try {
		using requests = sub.track.requests();
		for (const key of [1000n, 2000n, 3000n]) span(key);
		await begin();
		expect(await add(1100n, 3000n)).toEqual([1n, 2000n]);
		expect(await add(0n, 500n)).toEqual([2n, 0n]);
		defined(await requests.requestedFill()).close();
		expect(await add(1100n, 3000n)).toEqual([3n, 2000n]);
	} finally {
		await sub.close();
	}
});

// A bounded absolute range is a lookup of history, as the Rust `Start::Time` it maps to: it starts
// at its own start, and the skip below the first group held is named, not passed over.
test("lite-07 an added bounded range starts at its own start before a skip", async () => {
	const { sub, begin, add } = await historySubscription();
	try {
		for (const key of [1000, 3000]) sub.track.appendGroup(textFrame("x", Timestamp.fromMillis(key))).finish();
		await begin();
		expect(await add(0n, 3000n)).toEqual([1n, 0n]);
		expect(await sub.servedSequence()).toBe(1000n);
	} finally {
		await sub.close();
	}
});

for (const cached of [false, true]) {
	// A bounded range the copy floored starts where it was placed, as history does; an open one
	// clamps to delivery, since nothing upstream vouches for the groups below it.
	test(`lite-07 an added range on a relay without upstream placement (cached=${cached})`, async () => {
		const { sub, begin, add } = await historySubscription();
		try {
			hooks.receiveTrack(sub.track);
			if (!cached) hooks.dropAnchors(sub.track);
			hooks.startTrack(sub.track, { start: 3000n });
			hooks.answerEdge(sub.track);
			sub.serve(1000n);
			sub.serve(3000n);
			await begin();
			if (cached) hooks.cacheTrack(sub.track);
			expect(await add(1000n, 3000n)).toEqual([1n, 1000n]);
			expect(await add(1000n, 4000n)).toEqual([2n, 1000n]);
			// An open range follows the live edge, which only the uncached copy knows here.
			if (!cached) expect(await add(1000n)).toEqual([3n, 3000n]);
		} finally {
			await sub.close();
		}
	});
}

// An edit naming a Range ID the subscription never assigned violates the protocol.
test("lite-07 refuses an update retiring an unknown Range ID", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, prefill: [0n], ranges: [{ start: { absolute: 0n } }] });
	try {
		await replayUpdate({ priority: 0, ranges: [], remove: [1n] }).encode(sub.client.writer, version);
		await sub.serving;
		await expect(sub.client.reader.closed).rejects.toThrow();
	} finally {
		await sub.close();
	}
});

// A bounded window that resolves empty has no group to answer it, so the publisher answers it
// at once. The stream stays open for an update until the subscriber FINs, and the publisher
// FINs in reply, even when the FIN lands while the reply's write yields to the host.
test("lite-07 answers a bounded window that resolves empty and FINs in reply", async () => {
	const version = Version.DRAFT_07;
	const yielding = spyOn(writeBudget, "poll").mockImplementation(() => yieldNow());
	try {
		const sub = await servedSubscription({
			version,
			prefill: [0n, 1n, 2n, 3n, 4n, 5n],
			maxAge: Duration.millis(3_600_000),
			// A live join at the latest group, past its end.
			ranges: [{ start: liveAnchor(0), end: { absolute: 3n } }],
		});
		try {
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if (!("start" in resp)) throw new Error("expected SUBSCRIBE_START");
			expect(resp.start.start).toBeUndefined();
			sub.client.writer.close();
			expect(await decodeSubscribeResponseMaybe(sub.client.reader, version)).toBeUndefined();
		} finally {
			await sub.close();
		}
	} finally {
		yielding.mockRestore();
	}
});

// A relay can ingest back-to-back groups micro-reordered (the upstream leg sends
// newest-first). The older group is cached and in demand, so serving must still
// deliver it; a sequence cursor would skip it permanently.
test("lite draft-05: a late-arriving older group is still served", async () => {
	const sub = await servedSubscription({ startGroup: 1n });
	// A received copy: a local publisher's gap is skipped at once, so its late group is not.
	hooks.receiveTrack(sub.track);
	try {
		// Serve one at a time so arrival order at the publisher is the order given.
		sub.serve(1n);
		expect(await sub.servedSequence()).toBe(1n);
		sub.serve(3n);
		expect(await sub.servedSequence()).toBe(3n);

		// Group 2 lands after group 3 was already served.
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);
	} finally {
		await sub.close();
	}
});

// What a response gives up, as `[kind, start, end]`, or undefined for any other response.
function given(resp: SubscribeResponse): ["drop" | "skip" | "old", bigint, bigint] | undefined {
	if ("drop" in resp) return ["drop", resp.drop.start, resp.drop.end];
	if ("skip" in resp) return ["skip", resp.skip.start, resp.skip.end];
	if ("old" in resp) return ["old", resp.old.start, resp.old.end];
	return undefined;
}

// The SUBSCRIBE_DROP and SUBSCRIBE_OLD ranges a subscribe stream carried up to its FIN.
async function drops(reader: Reader, version: Version): Promise<[bigint, bigint][]> {
	const ranges: [bigint, bigint][] = [];
	for (;;) {
		const resp = await decodeSubscribeResponseMaybe(reader, version);
		if (!resp) return ranges;
		const hole = given(resp);
		if (hole && hole[0] !== "skip") ranges.push([hole[1], hole[2]]);
	}
}

// JS takes a group before opening its stream. Abort on either side of that handoff:
// queued behind a newer group, or already waiting for credit with its frames unread.
test.each(["queued", "opening"])("lite-07 drops an unread group aborted while %s", async (phase) => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, startGroup: 0n, routed: true });
	const opening = Promise.withResolvers<void>();
	const credit = Promise.withResolvers<void>();
	const open = sub.quic.createUnidirectionalStream.bind(sub.quic);
	sub.quic.createUnidirectionalStream = async (options) => {
		opening.resolve();
		await credit.promise;
		return open(options);
	};
	try {
		while (!sub.track.subscription.peek()) await sub.track.subscription.changed();
		const first = hooks.createEmpty(sub.track, 0n);
		first.writeFrame(textFrame("first", Timestamp.fromMillis(0)));
		if (phase === "opening") await opening.promise;
		sub.serve(1n);
		first.abort();
		await opening.promise;
		credit.resolve();
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);
		expect(given(await decodeSubscribeResponse(sub.client.reader, version))).toEqual(["drop", 0n, 1n]);
	} finally {
		credit.resolve();
		await sub.close();
	}
});

for (const version of [Version.DRAFT_06, Version.DRAFT_07]) {
	test(`lite ${version}: a SUBSCRIBE_DROP names an aborted group`, async () => {
		const sub = await servedSubscription({ version, startGroup: 0n });
		try {
			sub.serve(0n);
			expect(await sub.servedSequence()).toBe(0n);
			expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);

			hooks.createEmpty(sub.track, 1n).abort();
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if (!("drop" in resp)) throw new Error("expected SUBSCRIBE_DROP");
			expect([resp.drop.start, resp.drop.end]).toEqual([1n, 2n]);
		} finally {
			await sub.close();
		}
	});

	// A subscriber may stop a group stream before reading which group it carried, so the drop
	// is its only account of it. Mirrors the Rust `a_stopped_group_stream_is_dropped`.
	test(`lite ${version}: a stopped group stream is dropped`, async () => {
		const sub = await servedSubscription({ version, startGroup: 0n });
		try {
			// Left open, so only the stop ends its stream.
			const group = hooks.createEmpty(sub.track, 0n);
			group.writeFrame(textFrame("hello", Timestamp.fromMillis(0)));
			await sub.stopServed(StreamCode.Evicted);
			for (;;) {
				const resp = await decodeSubscribeResponse(sub.client.reader, version);
				if (!("drop" in resp)) continue;
				expect([resp.drop.start, resp.drop.end]).toEqual([0n, 1n]);
				break;
			}
		} finally {
			await sub.close();
		}
	});

	test(`lite ${version}: a routed track forwards its serving route's drop`, async () => {
		const sub = await servedSubscription({ version, startGroup: 0n, routed: true });
		try {
			sub.serve(0n);
			expect(await sub.servedSequence()).toBe(0n);
			expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);

			hooks.dropTrackGroups(sub.track, 1n, 3n, { reason: "drop" });
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if (!("drop" in resp)) throw new Error("expected SUBSCRIBE_DROP");
			expect([resp.drop.start, resp.drop.end]).toEqual([1n, 3n]);
		} finally {
			await sub.close();
		}
	});

	// Every drop is final, so a skip a relay learns of later goes out over no drop it already
	// forwarded. Mirrors the Rust `a_skip_goes_out_over_no_forwarded_drop`.
	test(`lite ${version}: a skip goes out over no forwarded drop`, async () => {
		const sub = await servedSubscription({ version, startGroup: 0n, routed: true });
		try {
			sub.serve(0n);
			expect(await sub.servedSequence()).toBe(0n);
			expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);

			hooks.dropTrackGroups(sub.track, 1n, 3n, { reason: "drop" });
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if (!("drop" in resp)) throw new Error("expected SUBSCRIBE_DROP");
			expect([resp.drop.start, resp.drop.end]).toEqual([1n, 3n]);

			hooks.skipTrackGroups(sub.track, 1n, 3n);
			sub.track.finish();
			sub.track.close();
			const holes: unknown[] = [];
			for (;;) {
				const next = await decodeSubscribeResponseMaybe(sub.client.reader, version);
				if (!next) break;
				const hole = given(next);
				if (hole) holes.push(hole);
				if ("end" in next && keepsSubscribeOpen(version)) break;
			}
			expect(holes).toEqual([]);
		} finally {
			await sub.close();
		}
	});

	// A stale (OLD) drop is final on its subscription, so a group handed out after it, as when a
	// front switches to a route that delivers what the old route reported stale, is not served.
	test(`lite ${version}: a group stays dropped after a stale drop`, async () => {
		// A live join reaching back to the oldest group, whose groups go stale past its max: lite-07
		// carries it as a range, and lite-06 as no start under its one max age.
		const live = hasRanges(version) ? { ranges: [within(TEST_MAX_DELAY_MS)] } : {};
		const sub = await servedSubscription({ version, ...live });
		try {
			sub.serve(0n);
			expect(await sub.servedSequence()).toBe(0n);
			expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);

			// Judged under a budget at least as wide as the join's max, so the verdict covers it.
			hooks.dropTrackGroups(sub.track, 1n, 2n, staleHole(60_000));
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			// Lite-07 names it stale under that budget; earlier versions drop it.
			expect(given(resp)).toEqual([hasSkip(version) ? "old" : "drop", 1n, 2n]);

			sub.serve(1n);
			sub.serve(2n);
			expect(await sub.servedSequence()).toBe(2n);
		} finally {
			await sub.close();
		}
	});

	for (const declared of [false, true]) {
		const named = declared && version === Version.DRAFT_07 ? "in SUBSCRIBE_SKIP" : "in SUBSCRIBE_DROP";
		test(`lite ${version}: the end sweep names a ${declared ? "declared skip" : "gap never declared"} ${named}`, async () => {
			const sub = await servedSubscription({ version, startGroup: 5n });
			try {
				sub.serve(5n);
				expect(await sub.servedSequence()).toBe(5n);
				await replayUpdate({ priority: 0, startGroup: 2n, ...restate(version) }).encode(
					sub.client.writer,
					version,
				);
				await flush();
				// Only a declared skip says groups 2 through 4 were never produced; a gap alone
				// might have held them, so it is not found.
				if (declared) hooks.skipTrackGroups(sub.track, 2n, 6n);
				sub.track.finish();
				sub.track.close();
				const holes: [string, bigint, bigint][] = [];
				for (;;) {
					const resp = await decodeSubscribeResponseMaybe(sub.client.reader, version);
					if (!resp) break;
					const hole = given(resp);
					if (hole) holes.push(hole);
					// Lite-07 keeps the stream open past SUBSCRIBE_END, after the sweep's drops.
					if ("end" in resp && keepsSubscribeOpen(version)) break;
				}
				// The added time range names misses from time 2, even before every held group.
				expect(holes).toEqual([[declared && hasSkip(version) ? "skip" : "drop", 2n, 5n]]);
			} finally {
				await sub.close();
			}
		});
	}
}

// The skips, drops, and stale verdicts a lite-07 subscribe stream carried, in order, up to
// SUBSCRIBE_END, or the first `count` of them.
async function holesToFinish(reader: Reader, count = Number.POSITIVE_INFINITY): Promise<[string, bigint, bigint][]> {
	const holes: [string, bigint, bigint][] = [];
	for (;;) {
		if (holes.length >= count) return holes;
		const resp = await decodeSubscribeResponseMaybe(reader, Version.DRAFT_07);
		if (!resp || "end" in resp) return holes;
		const hole = given(resp);
		if (hole) holes.push(hole);
	}
}

// Lite-07 ends a finished group's stream with GROUP_END, naming where the group ends, and a closed
// one's with a bare FIN. Mirrors the Rust `lite07_ends_a_finished_group_with_group_end`.
test("lite-07 ends a finished group with GROUP_END and a closed one with a bare FIN", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		const whole = hooks.createEmpty(sub.track, 0n);
		whole.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		whole.finishAt(500n);
		expect(await sub.servedGroup()).toMatchObject({ key: 0n, payloads: ["x"], end: 500n });
		sub.serve(1000n);
		const closed = await sub.servedGroup();
		expect([closed?.key, closed?.payloads, closed?.end]).toEqual([1000n, ["hello"], undefined]);
	} finally {
		await sub.close();
	}
});

// A metadata subscription's Group Stream carries each frame's header alone: its plain size plus one
// and its timestamp delta, with no payload, so an empty frame stays apart from GROUP_END. A compressed
// frame names its declared plain size. Mirrors the Rust `lite07_meta_serves_each_frame_header_alone`.
for (const compression of [undefined, "deflate"] as const) {
	test(`lite-07 serves a metadata subscription each frame's header alone (${compression ?? "plain"})`, async () => {
		const sub = await servedSubscription({ version: Version.DRAFT_07, ranges: [{}], meta: true, compression });
		try {
			const group = sub.track.appendGroup(textFrame("a".repeat(300), Timestamp.fromMillis(2)));
			group.writeFrame(textFrame("", Timestamp.fromMillis(3)));
			group.writeFrame(textFrame("hello", Timestamp.fromMillis(4)));
			group.finishAt(5n);
			expect(await sub.servedGroup()).toMatchObject({
				key: 2n,
				payloads: [],
				sizes: [300, 0, 5],
				times: [2n, 3n, 4n],
				end: 5n,
			});
		} finally {
			await sub.close();
		}
	});
}

// The delay budget can give up on a group whose DEFLATE payload stalls while its next header is ready:
// a metadata subscription still sends that header before the stream resets. Mirrors the Rust
// `lite07_meta_serves_an_open_deflate_header_before_judging_the_stall`.
test("lite-07 serves an open DEFLATE header before judging the stall", async () => {
	const clock = manual();
	const budget = 1_000;
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		ranges: [within(budget)],
		meta: true,
		compression: "deflate",
	});
	try {
		const old = sub.track.appendGroup(textFrame("head", Timestamp.fromMillis(0)));
		const served = sub.servedMetaSizes();
		await flush();
		const edge = hooks.createEmpty(sub.track, BigInt(budget));
		const next = edge.createFrame({ size: 1, timestamp: Timestamp.fromMillis(budget) });
		await clock.advance(Duration.millis(budget - 1));
		// In one turn, the old group opens its next frame and the budget gives it up.
		const expiring = clock.advance(Duration.millis(1));
		const open = old.createFrame({ size: 1, timestamp: Timestamp.fromMillis(1) });
		await expiring;
		const { sizes, reset } = await served;
		expect(sizes).toEqual([4, 1]);
		expect(toStreamCode(fromTransport(reset))).toBe(StreamCode.Old);
		for (const frame of [open, next]) {
			frame.write(new Uint8Array(1));
			frame.finish();
		}
	} finally {
		await sub.close();
	}
});

// Lite-07 carries unsigned timestamp deltas, and a GROUP_END's End counts from the last frame.
test("lite-07 GROUP_END counts from the last frame", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		const group = hooks.createEmpty(sub.track, 1000n);
		for (const ms of [1000, 1033, 1033, 1100]) group.writeFrame(textFrame("x", Timestamp.fromMillis(ms)));
		group.finishAt(1133n);
		expect(await sub.servedGroup()).toMatchObject({
			key: 1000n,
			times: [1000n, 1033n, 1033n, 1100n],
			endDelta: 33n,
			end: 1133n,
		});
	} finally {
		await sub.close();
	}
});

// A group may end at its last frame (delta 0), and a stream resumed past its last frame carries
// GROUP_END alone, counting from the group's start.
test("lite-07 GROUP_END may end a group at its last frame or a stream at its start", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		sub.track.appendGroup(textFrame("x", Timestamp.fromMillis(1040))).finishAt(1040n);
		expect(await sub.servedGroup()).toMatchObject({ key: 1040n, times: [1040n], endDelta: 0n, end: 1040n });
	} finally {
		await sub.close();
	}
	const later = await servedSubscription({
		version: Version.DRAFT_07,
		ranges: [{ start: { absolute: 2000n, frame: 1 } }],
	});
	try {
		later.track.appendGroup(textFrame("x", Timestamp.fromMillis(2000))).finishAt(2000n);
		expect(await later.servedGroup()).toMatchObject({
			key: 2000n,
			frameStart: 1,
			times: [],
			endDelta: 0n,
			end: 2000n,
		});
	} finally {
		await later.close();
	}
});

// An in-flight group a live join and a history range both want goes out at the live join's
// priority, then falls to the history range's once it ages past the join's max age, while a newer
// group the join still wants stays at its priority. Mirrors the Rust
// `lite07_a_group_falls_to_the_history_range_once_it_ages_past_the_live_join`.
test("lite draft-07: a group falls to the history range once it ages past the live join", async () => {
	using clock = manual();
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		ranges: [
			{ ...within(1000), priority: 5 },
			{ start: { time: 0n }, priority: 1, order: "ascending" },
		],
	});
	// Left open, so each stream stays ranked while the later groups arrive.
	const groups: GroupProducer[] = [];
	// A group starts at its first frame's millisecond.
	const write = async (ms: number) => {
		groups.push(sub.track.appendGroup(textFrame("x", Timestamp.fromMillis(ms))));
		expect(await sub.servedHeader()).toBe(BigInt(ms));
	};
	const orders = () => sub.quic.sendStreams.uni.map((stream) => stream.sendOrder);
	try {
		await write(0);
		await clock.advance(Duration.ZERO);
		expect(orders()).toEqual([sendOrder({ priority: 5 })]);

		// Group 0 reaches to group 1, a second and a half behind the edge; group 1 reaches the edge.
		await write(500);
		await write(2000);
		await clock.advance(Duration.ZERO);
		expect(orders()).toEqual([
			sendOrder({ priority: 1 }),
			sendOrder({ priority: 5, position: 1 }),
			sendOrder({ priority: 5 }),
		]);
	} finally {
		for (const group of groups) group.finish();
		await sub.close();
	}
});

// An update retuning a range's priority moves the in-flight groups it ranks, apart from the
// subscription's as a whole, which a range covering no group yet holds above it. Mirrors the Rust
// `lite07_a_retuned_range_moves_its_in_flight_groups`.
test("lite draft-07: a retuned range moves its in-flight groups", async () => {
	using clock = manual();
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		ranges: [
			{ start: { time: 0n }, priority: 2 },
			{ start: { absolute: 100n }, priority: 9 },
		],
	});
	const group = sub.track.appendGroup(textFrame("x", Timestamp.fromMillis(0)));
	try {
		expect(await sub.servedHeader()).toBe(0n);
		await clock.advance(Duration.ZERO);
		const stream = sub.quic.sendStreams.uni[0];
		expect(stream.sendOrder).toBe(sendOrder({ priority: 2 }));

		const before = sub.track.subscription.peek();
		await new SubscribeUpdate({
			priority: 9,
			ranges: [],
			retune: [[0n, { priority: 7, order: "descending", max: null }]],
		}).encode(sub.client.writer, Version.DRAFT_07);
		while (sub.track.subscription.peek() === before) await sub.track.subscription.changed();
		// The publisher re-ranks from the same update, so let everything it queued run.
		await clock.advance(Duration.ZERO);
		expect(stream.sendOrder).toBe(sendOrder({ priority: 7 }));
	} finally {
		group.finish();
		await sub.close();
	}
});

// Updates already buffered decode in microtasks alone, so only a yield lets another task run before
// the last of them. The CPU slice is stubbed to pass on every check, so this does not depend on load.
test("lite draft-07: a flood of updates yields to the host's other tasks", async () => {
	const UPDATES = 120;
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, ranges: [{ start: { time: 0n }, priority: 0 }] });
	const flood = await Writer.collect(version, async (w) => {
		for (let i = 1; i <= UPDATES; i++)
			await new SubscribeUpdate({
				priority: i,
				ranges: [],
				retune: [[0n, { priority: i, order: "descending", max: null }]],
			}).encode(w, version);
	});
	const applied = () => topPolicy(sub.track.subscription.peek())?.priority ?? 0;
	// biome-ignore lint/style/noRestrictedGlobals: stubs the host CPU clock the budget reads.
	const host = performance;
	let fakeNow = 0;
	const clock = spyOn(host, "now").mockImplementation(() => (fakeNow += 5));
	// The write must not yield, or the task below would run before the publisher holds the flood.
	const writes = spyOn(writeBudget, "poll").mockReturnValue(undefined);
	try {
		await settle();
		const written = sub.client.writer.write(flood);
		await yieldNow();
		expect(applied()).toBeLessThan(UPDATES);
		await written;
		while (applied() < UPDATES) await yieldNow();
	} finally {
		writes.mockRestore();
		clock.mockRestore();
		await sub.close();
	}
});

// Placing the frame bounds sorts every live range, so updates the serving loop has yet to take
// place them once between them, still from every range each one added or retired.
test("lite draft-07: updates taken together place the frame bounds once", async () => {
	const UPDATES = 40n;
	const version = Version.DRAFT_07;
	const partial = (group: bigint): WireRange => ({
		start: { absolute: group, frame: 1 },
		end: { absolute: group, frame: 2 },
	});
	const sub = await servedSubscription({
		version,
		gated: true,
		frames: ["a", "b", "c"],
		// A lone slice of one group is fetched rather than subscribed.
		ranges: [partial(0n), partial(1000n)],
	});
	const starts = spyOn(subscribeModule, "positionFrames");
	const stops = spyOn(subscribeModule, "positionStops");
	try {
		// Its SUBSCRIBE_START holds the loop while the updates decode.
		sub.serve(0n);
		await sub.parked;
		const flood = await Writer.collect(version, async (w) => {
			for (let i = 1n; i <= UPDATES; i++)
				// Each odd group's range, whose Range ID follows the first two, is retired by the next update.
				await new SubscribeUpdate({
					priority: 0,
					remove: i % 2n === 0n ? [i] : [],
					ranges: [partial(i)],
				}).encode(w, version);
		});
		await sub.client.writer.write(flood);
		await settle();
		expect(sub.track.subscription.peek()?.ranges).toHaveLength(2 + Number(UPDATES / 2n));
		expect([starts.mock.calls.length, stops.mock.calls.length]).toEqual([0, 0]);

		sub.release();
		expect(await sub.servedGroup()).toMatchObject({ key: 0n, frameStart: 1, payloads: ["b"] });
		await settle();
		expect([starts.mock.calls.length, stops.mock.calls.length]).toEqual([1, 1]);
		for (let key = 1n; key <= UPDATES; key++) {
			sub.serve(key);
			if (key % 2n === 0n) expect(await sub.servedGroup()).toMatchObject({ key, frameStart: 1, payloads: ["b"] });
		}
	} finally {
		starts.mockRestore();
		stops.mockRestore();
		await sub.close();
	}
});

// A range an update adds over a group already in flight moves it, and so does one re-adding a
// retired range's span under a new Range ID. Mirrors the Rust
// `lite07_an_edit_moves_the_in_flight_groups_it_covers`.
test("lite draft-07: an edit moves the in-flight groups it covers", async () => {
	using clock = manual();
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		ranges: [{ start: { time: 0n }, priority: 2 }],
	});
	const group = sub.track.appendGroup(textFrame("x", Timestamp.fromMillis(0)));
	const edit = async (remove: bigint[], priority: number) => {
		const before = sub.track.subscription.peek();
		await new SubscribeUpdate({ priority: 1, remove, ranges: [{ start: { time: 0n }, priority }] }).encode(
			sub.client.writer,
			Version.DRAFT_07,
		);
		while (sub.track.subscription.peek() === before) await sub.track.subscription.changed();
		await clock.advance(Duration.ZERO);
	};
	try {
		expect(await sub.servedHeader()).toBe(0n);
		await clock.advance(Duration.ZERO);
		const stream = sub.quic.sendStreams.uni[0];
		expect(stream.sendOrder).toBe(sendOrder({ priority: 2 }));

		await edit([], 7);
		expect(stream.sendOrder).toBe(sendOrder({ priority: 7 }));
		await edit([0n, 1n], 4);
		expect(stream.sendOrder).toBe(sendOrder({ priority: 4 }));
	} finally {
		group.finish();
		await sub.close();
	}
});

// A live join waiting on its upstream's answer covers a history group in flight; once the upstream
// places it past that group, the group falls to the history range's priority with no update.
// Mirrors the Rust `lite07_a_placed_join_reranks_in_flight_history_without_an_edit`.
test("lite draft-07: a placed join re-ranks in-flight history without an edit", async () => {
	using clock = manual();
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		received: {},
		awaitsEdge: true,
		ranges: [
			{ start: { time: 0n }, priority: 2 },
			{ ...within(10_000), priority: 7 },
		],
	});
	const group = sub.track.appendGroup(textFrame("x", Timestamp.fromMillis(0)));
	try {
		expect(await sub.servedHeader()).toBe(0n);
		await clock.advance(Duration.ZERO);
		const stream = sub.quic.sendStreams.uni[0];
		expect(stream.sendOrder).toBe(sendOrder({ priority: 7 }));

		hooks.reportOldest(sub.track, { group: 5n });
		await clock.advance(Duration.ZERO);
		expect(stream.sendOrder).toBe(sendOrder({ priority: 2 }));
	} finally {
		group.finish();
		await sub.close();
	}
});

// The same through a front's route, whose reader places the join as its copy does. Mirrors the Rust
// `lite07_a_relay_placed_join_reranks_in_flight_history_without_an_edit`.
test("lite draft-07: a routed placed join re-ranks in-flight history without an edit", async () => {
	using clock = manual();
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		routed: true,
		received: {},
		awaitsEdge: true,
		ranges: [
			{ start: { time: 0n }, priority: 2 },
			{ ...within(10_000), priority: 7 },
		],
	});
	const group = sub.track.appendGroup(textFrame("x", Timestamp.fromMillis(0)));
	try {
		expect(await sub.servedHeader()).toBe(0n);
		await clock.advance(Duration.ZERO);
		const stream = sub.quic.sendStreams.uni[0];
		expect(stream.sendOrder).toBe(sendOrder({ priority: 7 }));

		hooks.reportOldest(sub.track, { group: 5n });
		await clock.advance(Duration.ZERO);
		expect(stream.sendOrder).toBe(sendOrder({ priority: 2 }));
	} finally {
		group.finish();
		await sub.close();
	}
});

// TEMPORARY MIGRATION, delete with `keepsLater`: a deployed 0.22.0..0.22.4 peer sends a `Min Age` of 0
// beside a wider `Max Age` to join at the latest group and keep every later one within that max. It
// gets nothing from before the group it joined at, asks its track for none of it, and a retune moves
// it nowhere. Mirrors the Rust `lite07_a_min_age_of_zero_keeps_the_groups_since_it_joined`.
test.each([null, 60_000])("lite-07: a 0.22 join with Min Age 0 and Max Age %s keeps later groups", async (max) => {
	const version = Version.DRAFT_07;
	const range: WireRange = { start: { live: { latest: true, max } } };
	const sub = await servedSubscription({ version, prefill: [0n, 1n, 2n], ranges: [range] });
	const asked = () => sub.track.subscription.peek();
	try {
		const start = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("start" in start)) throw new Error("expected SUBSCRIBE_START");
		expect(start.start.start).toBe(2n);
		expect(await sub.servedSequence()).toBe(2n);
		const wider = max === null ? null : Duration.millis(max);
		expect(asked()?.ranges).toEqual([{ start: { live: { min: null, max: wider } } }]);
		expect(asked()?.placed).toEqual(new Map([[0, 2n]]));

		// Every later group goes out, though a newer one supersedes each at once.
		for (const key of [3n, 4n, 5n]) sub.serve(key);
		const served = [await sub.servedSequence(), await sub.servedSequence(), await sub.servedSequence()];
		expect(served.sort()).toEqual([3n, 4n, 5n]);

		await new SubscribeUpdate({
			priority: 0,
			ranges: [],
			retune: [[0n, { priority: 3, order: "descending", max: 90_000 }]],
		}).encode(sub.client.writer, version);
		while (asked()?.ranges?.[0]?.priority !== 3) await sub.track.subscription.changed();
		expect(asked()?.placed).toEqual(new Map([[0, 2n]]));
		sub.serve(6n);
		expect(await sub.servedSequence()).toBe(6n);
	} finally {
		await sub.close();
	}
});

// A retune changes only a resolved time range's policy: the range keeps the group it resolved to
// rather than looking its time up again. Mirrors the Rust
// `lite07_a_retune_keeps_a_time_range_where_it_resolved`.
test("lite draft-07: a retune keeps a time range where it resolved", async () => {
	using clock = manual();
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		ranges: [{ start: { time: 4500n }, priority: 2 }],
	});
	const groups = [4000, 5000].map((ms) => sub.track.appendGroup(textFrame("x", Timestamp.fromMillis(ms))));
	try {
		expect([await sub.servedHeader(), await sub.servedHeader()].sort()).toEqual([4000n, 5000n]);
		await clock.advance(Duration.ZERO);

		const before = sub.track.subscription.peek();
		await new SubscribeUpdate({
			priority: 7,
			ranges: [],
			retune: [[0n, { priority: 7, order: "ascending", max: null }]],
		}).encode(sub.client.writer, Version.DRAFT_07);
		while (sub.track.subscription.peek() === before) await sub.track.subscription.changed();
		expect(sub.track.subscription.peek()?.ranges).toEqual([
			expect.objectContaining({ start: 4000n, priority: 7, order: "ascending" }),
		]);
	} finally {
		for (const group of groups) group.finish();
		await sub.close();
	}
});

// A retune lifting a live join's max takes the limit away rather than keeping the old one.
test("lite draft-07: a retune to no max lifts a live join's limit", async () => {
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		ranges: [within(100)],
	});
	try {
		const before = sub.track.subscription.peek();
		await new SubscribeUpdate({
			priority: 0,
			ranges: [],
			retune: [[0n, { priority: 0, order: "descending", max: null }]],
		}).encode(sub.client.writer, Version.DRAFT_07);
		while (sub.track.subscription.peek() === before) await sub.track.subscription.changed();
		const start = sub.track.subscription.peek()?.ranges?.[0]?.start;
		expect(start && typeof start === "object" && "live" in start ? start.live.max : "not a join").toBeNull();
	} finally {
		await sub.close();
	}
});

// A subscription starting partway into a group gets a stream with Frame Start above 0, whose first
// delta still counts from the group's start: it carries no frame 0 to count from.
test("lite-07 counts a resumed stream's first delta from the group's start", async () => {
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		ranges: [{ start: { absolute: 1000n, frame: 1 } }],
	});
	try {
		const group = hooks.createEmpty(sub.track, 1000n);
		for (const ms of [1000, 1033, 1066]) group.writeFrame(textFrame("x", Timestamp.fromMillis(ms)));
		group.finishAt(1100n);
		expect(await sub.servedGroup()).toMatchObject({
			key: 1000n,
			frameStart: 1,
			times: [1033n, 1066n],
			end: 1100n,
		});
	} finally {
		await sub.close();
	}
});

// A declared skip goes out as SUBSCRIBE_SKIP as soon as the publisher learns of it, even below a
// group it serves. Mirrors the Rust `lite07_skips_a_declared_skip`.
test("lite-07 sends a declared skip below a served group as SUBSCRIBE_SKIP", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		sub.serve(3n);
		hooks.skipTrackGroups(sub.track, 1n, 3n);
		expect(await sub.servedSequence()).toBe(3n);
		sub.track.finish();
		sub.track.close();
		expect(await holesToFinish(sub.client.reader)).toEqual([["skip", 1n, 3n]]);
	} finally {
		await sub.close();
	}
});

// A live join placed at a track's first group names the skip its append declared below it, though
// the join's window starts at that group: a reader tells the track's first packet by it. Mirrors
// the Rust `lite07_a_join_at_the_first_group_names_the_skip_below_it`.
test("lite-07 names the skip below a live join placed at the track's first group", async () => {
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		ranges: [{ start: liveAnchor(0) }],
	});
	try {
		const group = hooks.appendEmpty(sub.track, Timestamp.fromMillis(5));
		group.writeFrame(textFrame("x", Timestamp.fromMillis(5)));
		group.finish();
		expect((await sub.servedGroup())?.key).toBe(5n);
		sub.track.finish();
		sub.track.close();
		expect(await holesToFinish(sub.client.reader)).toEqual([["skip", 0n, 5n]]);
	} finally {
		await sub.close();
	}
});

// A relay learns its upstream's skip below the track's first group on the subscribe stream, which
// can land after the group's own stream: a join already placed at that group still names the skip
// once it arrives. One short of key 0 proves nothing about the first group and stays untold.
// Mirrors the Rust `lite07_a_skip_below_the_first_group_learned_after_the_join_is_named` and
// `lite07_a_late_skip_short_of_key_zero_stays_untold`.
test("lite-07 names a skip below the track's first group learned after the join", async () => {
	const cases: [WireRange, boolean, bigint, [string, bigint, bigint][]][] = [
		[within(1000), false, 0n, [["skip", 0n, 5n]]],
		[within(1000), true, 0n, [["skip", 0n, 5n]]],
		[within(0), false, 0n, [["skip", 0n, 5n]]],
		[within(0), false, 1n, []],
	];
	for (const [range, routed, from, expected] of cases) {
		const sub = await servedSubscription({
			version: Version.DRAFT_07,
			ranges: [range],
			routed,
		});
		try {
			const group = hooks.createEmpty(sub.track, 5n);
			group.writeFrame(textFrame("x", Timestamp.fromMillis(5)));
			group.finish();
			expect((await sub.servedGroup())?.key).toBe(5n);
			// Held open, since closing the last handle skips every key the producer never made.
			using requests = sub.track.requests();
			requests.skipGroups(from, 5n);
			// Read before the track ends, whose end would wake the loop on its own.
			const named = expected.length > 0 ? await holesToFinish(sub.client.reader, expected.length) : [];
			sub.track.finish();
			sub.track.close();
			expect([...named, ...(await holesToFinish(sub.client.reader))]).toEqual(expected);
		} finally {
			await sub.close();
		}
	}
});

// Appending names the starts between one group's End and the next group's start with
// SUBSCRIBE_SKIP: a pause, or a sparse data track's gaps. Contiguous groups, each starting at the
// previous End, skip nothing, and the starts inside each span are accounted for by its GROUP_END.
test("lite-07 skips a pause and a sparse track's gaps, but nothing between contiguous groups", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		const append = (start: number, end: number) => {
			const group = hooks.appendEmpty(sub.track, Timestamp.fromMillis(start));
			group.writeFrame(textFrame("x", Timestamp.fromMillis(start)));
			group.finishAt(BigInt(end));
		};
		// Contiguous: each starts at the previous End.
		append(0, 500);
		expect(await sub.servedGroup()).toMatchObject({ key: 0n, end: 500n });
		append(500, 1000);
		expect(await sub.servedGroup()).toMatchObject({ key: 500n, end: 1000n });
		// A pause: [1000, 1700) is named.
		append(1700, 2000);
		expect(await sub.servedGroup()).toMatchObject({ key: 1700n, end: 2000n });
		// A sparse track whose groups end at their start: each skip starts just past it.
		append(2100, 2100);
		expect(await sub.servedGroup()).toMatchObject({ key: 2100n, endDelta: 0n, end: 2100n });
		append(2200, 2200);
		expect(await sub.servedGroup()).toMatchObject({ key: 2200n, end: 2200n });
		sub.track.finish();
		sub.track.close();
		expect(await holesToFinish(sub.client.reader)).toEqual([
			["skip", 1000n, 1700n],
			["skip", 2000n, 2100n],
			["skip", 2101n, 2200n],
		]);
	} finally {
		await sub.close();
	}
});

// A drop of a group held whole names its span, so the subscriber accounts for the starts inside it.
test("lite-07 drops a whole group's span", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		const group = hooks.createEmpty(sub.track, 0n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		group.finishAt(500n);
		// Lite-07 names a stopped stream only for an eviction before the header is acknowledged.
		await sub.stopServed(StreamCode.Evicted);
		expect(await holesToFinish(sub.client.reader, 1)).toEqual([["drop", 0n, 500n]]);
	} finally {
		await sub.close();
	}
});

// A group whose stream failed before its End was known still has the starts inside its span named
// once it finishes whole: no GROUP_END went out for them on this subscription.
test("lite-07 names the span of a group that finished whole after its stream failed", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		const group = hooks.createEmpty(sub.track, 0n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		await sub.stopServed(StreamCode.Evicted);
		expect(await holesToFinish(sub.client.reader, 1)).toEqual([["drop", 0n, 1n]]);
		group.finishAt(500n);
		sub.serve(1000n);
		expect((await sub.servedGroup())?.key).toBe(1000n);
		sub.track.finish();
		sub.track.close();
		// Without the span, only [500, 1000) would be named.
		expect(await holesToFinish(sub.client.reader)).toEqual([["drop", 1n, 1000n]]);
	} finally {
		await sub.close();
	}
});

// A skipped run goes out as SUBSCRIBE_SKIP ahead of a drop of the group above it. Mirrors the Rust
// `lite07_sends_a_skip_ahead_of_a_drop`.
test("lite-07 sends a skip ahead of a drop of the group above it", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		// Left open, so only the stop ends its stream.
		const above = hooks.createEmpty(sub.track, 3n);
		above.writeFrame(textFrame("hello", Timestamp.fromMillis(3)));
		hooks.skipTrackGroups(sub.track, 1n, 3n);
		await sub.stopServed(StreamCode.Evicted);
		expect(await holesToFinish(sub.client.reader, 2)).toEqual([
			["skip", 1n, 3n],
			["drop", 3n, 4n],
		]);
	} finally {
		await sub.close();
	}
});

// A huge declared skip goes out as one SUBSCRIBE_SKIP, at a cost independent of its length.
// Mirrors Rust.
test("lite-07 skips a huge run at once", async () => {
	const FAR = 1n << 61n;
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		hooks.skipTrackGroups(sub.track, 1n, FAR);
		sub.track.finish();
		sub.track.close();
		const codes: string[] = [];
		const skips: bigint[][] = [];
		for (;;) {
			const resp = await decodeSubscribeResponseMaybe(sub.client.reader, Version.DRAFT_07);
			if (!resp) break;
			const hole = given(resp);
			if (hole?.[0] === "skip") skips.push([hole[1], hole[2]]);
			else if (hole) codes.push(hole[0]);
			if ("end" in resp) break;
		}
		expect([codes, skips]).toEqual([[], [[1n, FAR]]]);
	} finally {
		await sub.close();
	}
});

// Report a cut before delivery moves on. Once accounted for, the cut stays dropped
// through both a re-creation and the final sweep.
test("lite draft-06: a reported cut stays dropped when re-created", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_06, startGroup: 0n });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06))).toBe(true);

		const cut = hooks.createEmpty(sub.track, 1n);
		hooks.abortGroup(cut, new Error("cut"));
		const resp = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
		if (!("drop" in resp)) throw new Error("expected SUBSCRIBE_DROP");
		expect([resp.drop.start, resp.drop.end]).toEqual([1n, 2n]);

		sub.serve(1n);
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);
		sub.track.finish();
		sub.track.close();
		expect(await drops(sub.client.reader, Version.DRAFT_06)).toEqual([]);
	} finally {
		await sub.close();
	}
});

// A group stream that never completes after its FIN still holds the connection. Like the
// Rust `GroupServe`, the publisher waits on it only while the age budget keeps the group:
// the newest group is never stale, and once its successor arrived a full budget ago the
// stream is reset with `Old` and the group dropped. Lite-07 resets it too, though its
// GROUP_END already went out: stale bytes must not hold the send window.
test.each([
	["draft-06", Version.DRAFT_06],
	["draft-07", Version.DRAFT_07],
])("lite %s: a group stream that never completes is reset once the group goes stale", async (_, version) => {
	const clock = manual();
	const budget = 1_000;
	// The track's max age caps the subscription's budget.
	const sub = await servedSubscription({
		version,
		startGroup: 0n,
		maxAge: Duration.millis(budget),
	});
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);

		let reason: unknown;
		const reset = sub.stall().then((value) => {
			reason = value;
		});
		sub.serve(1n);
		expect(await sub.servedHeader()).toBe(1n);
		await flush();
		await clock.advance(Duration.millis(budget * 10));
		expect(reason).toBeUndefined();

		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);
		await clock.advance(Duration.millis(budget - 1));
		expect(reason).toBeUndefined();
		await clock.advance(Duration.millis(1));
		await reset;
		expect(toStreamCode(fromTransport(reason))).toBe(StreamCode.Old);
		const resp = await decodeSubscribeResponse(sub.client.reader, version);
		expect(given(resp)).toEqual(["drop", 1n, 2n]);
	} finally {
		await sub.close();
	}
});

// A live join's `Range End` bounds which groups it delivers, not what ages them: a newer group past it,
// never sent, still expires the one before it a full max age after arriving, as with no end. Mirrors
// the Rust `lite07_a_group_past_the_range_end_expires_the_one_before_it`.
test.each([
	["Joined with no end", { joined: { absolute: 1n, frame: 0, max: 1_000 } }, undefined, false],
	["bounded Joined", { joined: { absolute: 1n, frame: 0, max: 1_000 } }, 4n, false],
	["bounded Live", { live: { latest: false, max: 1_000 } }, 4n, false],
	["Joined narrowed by an update", { joined: { absolute: 1n, frame: 0, max: 1_000 } }, 4n, true],
	["Live narrowed by an update", { live: { latest: false, max: 1_000 } }, 4n, true],
] satisfies [string, WireAnchor, bigint | undefined, boolean][])(
	"lite draft-07: a group past the Range End expires the one before it: %s",
	async (_, start, end, update) => {
		const clock = manual();
		const version = Version.DRAFT_07;
		const open: NonNullable<Subscribe["ranges"]> = [{ start }];
		const bounded = open.map((range) => ({
			...range,
			end: end === undefined ? undefined : { absolute: end, frame: 0 },
		}));
		const sub = await servedSubscription({ version, prefill: [1n, 2n], ranges: update ? open : bounded });
		try {
			expect([await sub.servedSequence(), await sub.servedSequence()].sort()).toEqual([1n, 2n]);
			let reason: unknown;
			void sub.stall().then((value) => {
				reason = value;
			});
			sub.serve(3n);
			expect(await sub.servedHeader()).toBe(3n);
			if (update) {
				await new SubscribeUpdate({ priority: 0, remove: [0n], ranges: bounded }).encode(
					sub.client.writer,
					version,
				);
			}
			await flush();
			await clock.advance(Duration.millis(10_000));
			expect(reason).toBeUndefined();

			sub.serve(4n);
			await flush();
			await clock.advance(Duration.millis(999));
			await flush();
			expect(reason).toBeUndefined();
			await clock.advance(Duration.millis(1));
			await flush();
			expect(toStreamCode(fromTransport(reason))).toBe(StreamCode.Old);
		} finally {
			await sub.close();
		}
	},
);

// A bounded live join wholly behind the live edge under a zero max age names its groups old, while
// history over them delivers them. Mirrors the Rust
// `lite07_a_bounded_join_behind_the_edge_is_old_and_history_is_not`.
test("lite draft-07: a bounded join behind the edge is old, and history is not", async () => {
	manual();
	const version = Version.DRAFT_07;
	const end = { absolute: 3n, frame: 0 };
	const prefill = [1n, 2n, 3n, 4n, 5n];
	const join = await servedSubscription({
		version,
		prefill,
		ranges: [{ start: { joined: { absolute: 1n, frame: 0, max: 0 } }, end }],
	});
	try {
		const old: bigint[] = [];
		while (old.length < 2) {
			const resp = await decodeSubscribeResponse(join.client.reader, version);
			if (!("old" in resp)) continue;
			for (let key = resp.old.start; key < resp.old.end; key++) old.push(key);
		}
		expect(old).toEqual([1n, 2n]);
	} finally {
		await join.close();
	}
	const history = await servedSubscription({
		version,
		prefill,
		ranges: [{ start: { absolute: 1n, frame: 0 }, end }],
	});
	try {
		expect([await history.servedSequence(), await history.servedSequence()].sort()).toEqual([1n, 2n]);
	} finally {
		await history.close();
	}
});

// The drops, skips, and stale verdicts on a lite-07 subscribe stream up to its SUBSCRIBE_END.
async function holesToEnd(reader: Reader): Promise<unknown[]> {
	const holes: unknown[] = [];
	for (;;) {
		const next = await decodeSubscribeResponseMaybe(reader, Version.DRAFT_07);
		if (!next) return holes;
		const hole = given(next);
		if (hole) holes.push(hole);
		if ("end" in next) return holes;
	}
}

// A lite-07 stream that expires as stale resets with OLD, whether its group is still arriving (as a
// relay's copy from upstream) or went out whole with its FIN unacknowledged, and is named in one stale
// drop: a final drop the reader reaches for it later does not go out over it, and a widening that
// admits it again does not re-offer it, since every drop is final.
test.each([
	["still arriving", true],
	["sent whole", false],
])("lite draft-07: an expired stream %s resets and is dropped once", async (_, arriving) => {
	const clock = manual();
	const budget = 1_000;
	// Replaces Range ID `id` with a live join reaching back to the oldest group, whose groups expire
	// `max` milliseconds behind the live edge.
	const update = (max: number, id: bigint) =>
		new SubscribeUpdate({ priority: 1, remove: [id], ranges: [within(max)] }).encode(
			sub.client.writer,
			Version.DRAFT_07,
		);
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_07))).toBe(true);
		await update(budget, 0n);
		// The restated range resolves at once.
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_07))).toBe(true);

		let reset: unknown;
		void sub.stall().then((reason) => {
			reset = reason;
		});
		if (arriving) hooks.createEmpty(sub.track, 1n).writeFrame(textFrame("hello", Timestamp.fromMillis(1)));
		else sub.serve(1n);
		expect(await sub.servedHeader()).toBe(1n);
		await flush();
		await clock.advance(Duration.millis(budget * 10));
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);
		await clock.advance(Duration.millis(budget));
		await flush();
		expect(toStreamCode(fromTransport(reset))).toBe(StreamCode.Old);

		hooks.dropTrackGroups(sub.track, 1n, 2n, { reason: "drop" });
		await update(budget * 100, 1n);
		await flush();
		sub.serve(3n);
		expect(await sub.servedSequence()).toBe(3n);
		sub.track.finish();
		sub.track.close();
		expect(await holesToEnd(sub.client.reader)).toEqual([["old", 1n, 2n]]);
	} finally {
		await sub.close();
	}
});

// A reliable reset preserves the header, so neither path owes a drop.
test.each([true, false])("lite draft-07: expiry with FIN pending and payload acknowledged=%s", async (acked) => {
	const clock = manual();
	const budget = 1_000;
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, startGroup: 0n, reliable: true });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);
		await new SubscribeUpdate({ priority: 1, remove: [0n], ranges: [within(budget)] }).encode(
			sub.client.writer,
			version,
		);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);

		const fin = Promise.withResolvers<void>();
		sub.reliable.fin = fin.promise;
		sub.reliable.acked = false;
		sub.serve(1n);
		expect(await sub.servedHeader()).toBe(1n);
		await flush();
		sub.reliable.acked = acked;
		sub.reliable.fin = true;
		await clock.advance(Duration.millis(budget * 10));
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);
		await clock.advance(Duration.millis(budget));
		await flush();
		expect(sub.reliable.resets).toEqual(
			acked ? [] : [{ offset: await headerSize(version, 1n), code: StreamCode.Old }],
		);
		if (acked) fin.resolve();

		sub.track.finish();
		sub.track.close();
		expect(await holesToEnd(sub.client.reader)).toEqual([]);
	} finally {
		await sub.close();
	}
});

// Lite-07: a stale stream reset after its GROUP_END went out may cut the GROUP_END on the wire, so
// the starts it accounted for are named again, with a skip. Mirrors the Rust
// `lite07_a_cut_group_end_is_named_again`.
test("lite draft-07: a reset that cut a GROUP_END names its span's starts again", async () => {
	const clock = manual();
	const budget = 1_000;
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, startGroup: 0n, reliable: true });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);
		await new SubscribeUpdate({ priority: 1, remove: [0n], ranges: [within(budget)] }).encode(
			sub.client.writer,
			version,
		);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);

		// Its FIN, after the GROUP_END naming its span [1, 3), is never acknowledged.
		sub.reliable.acked = false;
		sub.reliable.fin = false;
		const group = hooks.createEmpty(sub.track, 1n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(1)));
		group.finishAt(3n);
		expect(await sub.servedHeader()).toBe(1n);
		await flush();
		sub.reliable.fin = true;
		await clock.advance(Duration.millis(budget * 10));
		await flush();
		expect(sub.reliable.resets).toEqual([]);
		sub.serve(3n);
		expect(await sub.servedSequence()).toBe(3n);
		await clock.advance(Duration.millis(budget));
		await flush();
		expect(sub.reliable.resets).toEqual([{ offset: await headerSize(version, 1n), code: StreamCode.Old }]);
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			skip: { start: 2n, end: 3n },
		});
	} finally {
		await sub.close();
	}
});

// Lite-07: a group stream this side resets after its header, whatever for, still delivers that header
// where the transport can, which accounts for the group, so no drop names it. A browser's WebTransport
// cannot, nor can a qmux peer without RESET_STREAM_AT, so there a drop still does. Mirrors the Rust
// `lite07_a_reset_after_the_header_delivers_it_and_names_nothing`.
test.each([
	["a transport that resets reliably", true],
	["a qmux peer without RESET_STREAM_AT", "plain"],
	["a browser's WebTransport", false],
] as const)("lite-07 over %s: a group aborted after its header", async (_, reliable) => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, startGroup: 0n, reliable });
	try {
		const group = hooks.createEmpty(sub.track, 0n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		expect(await sub.servedHeader()).toBe(0n);
		await flush();
		hooks.abortGroup(group, new StreamError(StreamCode.Evicted, { message: "evicted" }));
		await flush();
		sub.track.finish();
		sub.track.close();
		expect(await holesToEnd(sub.client.reader)).toEqual(reliable === true ? [] : [["drop", 0n, 1n]]);
		const resets = {
			true: [{ offset: await headerSize(version, 0n), code: StreamCode.Evicted }],
			plain: [{ code: StreamCode.Evicted }],
			false: [],
		}[`${reliable}`];
		expect(sub.reliable.resets).toEqual(resets);
	} finally {
		await sub.close();
	}
});

// Lite-07 names a stopped group stream in SUBSCRIBE_DROP only when the stop evicted it before the peer
// acknowledged its GROUP header: otherwise the subscriber read which group the stream carried, and
// stopped it knowing, as a duplicate (CANCEL) or wanting none of it. Mirrors the Rust
// `lite07_names_only_an_eviction_before_the_header_is_acknowledged`.
test.each([
	["EVICTED before the header is acknowledged", StreamCode.Evicted, false, true],
	["EVICTED after the header is acknowledged", StreamCode.Evicted, true, false],
	["CANCEL", StreamCode.Cancel, false, false],
	["OLD", StreamCode.Old, false, false],
] as const)("lite-07 a group stream stopped with %s", async (_, code, acked, named) => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, startGroup: 0n, reliable: true });
	try {
		sub.reliable.acked = acked;
		// Left open, so only the stop ends its stream.
		const group = hooks.createEmpty(sub.track, 0n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		expect(await sub.stopAfterHeader(code)).toBe(0n);
		await flush();
		sub.track.finish();
		sub.track.close();
		expect(await holesToEnd(sub.client.reader)).toEqual(named ? [["drop", 0n, 1n]] : []);
	} finally {
		await sub.close();
	}
});

// Lite-07: a stream reset after its header but before its GROUP_END still accounts for its group, but
// tells none of the starts inside its span: once the group finishes whole, they are skipped while the
// track is live, and once only. Mirrors the Rust `lite07_a_reset_before_the_group_end_skips_its_span`.
test("lite-07 a reset before the GROUP_END skips the span once the group ends", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, startGroup: 0n, reliable: true });
	try {
		// Left open, so the span is unknown when the stop ends its stream.
		const group = hooks.createEmpty(sub.track, 0n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		expect(await sub.stopAfterHeader(StreamCode.Cancel)).toBe(0n);
		await flush();
		expect(sub.reliable.resets).toHaveLength(1);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);
		group.finishAt(3n);
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			skip: { start: 1n, end: 3n },
		});
		sub.track.finish();
		sub.track.close();
		expect(await holesToEnd(sub.client.reader)).toEqual([]);
	} finally {
		await sub.close();
	}
});

// A lite-07 stream whose group expires mid-frame resets with OLD at once rather than wait for the
// frame, as the Rust `GroupServe` does.
test("lite draft-07: a stream expiring mid-frame resets at once", async () => {
	const clock = manual();
	const budget = 1_000;
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 0n });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_07))).toBe(true);
		await new SubscribeUpdate({ priority: 1, remove: [0n], ranges: [within(budget)] }).encode(
			sub.client.writer,
			Version.DRAFT_07,
		);
		expect("start" in (await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_07))).toBe(true);

		let reset: unknown;
		void sub.stall().then((reason) => {
			reset = reason;
		});
		const group = hooks.createEmpty(sub.track, 1n);
		const frame = group.createFrame({ size: 10, timestamp: Timestamp.fromMillis(1) });
		frame.write(new Uint8Array(5));
		expect(await sub.servedHeader()).toBe(1n);
		await flush();
		await clock.advance(Duration.millis(budget * 10));
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);
		expect(reset).toBeUndefined();
		await clock.advance(Duration.millis(budget));
		await flush();
		expect(toStreamCode(fromTransport(reset))).toBe(StreamCode.Old);
	} finally {
		await sub.close();
	}
});

// An update that lowers the start below SUBSCRIBE_START asks for those groups too, so the
// end sweep drops them, as the Rust publisher does.
test("lite draft-06: an update lowering the start is swept at the end", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_06, startGroup: 5n });
	try {
		sub.serve(5n);
		expect(await sub.servedSequence()).toBe(5n);
		await replayUpdate({ priority: 0, startGroup: 2n }).encode(sub.client.writer, Version.DRAFT_06);
		await flush();
		sub.track.finish();
		sub.track.close();
		expect(await drops(sub.client.reader, Version.DRAFT_06)).toEqual([[2n, 5n]]);
	} finally {
		await sub.close();
	}
});

// A raised floor sends no early drop: a later update may lower it again, and the
// subscriber cannot take back a drop for the groups that reopens.
test("lite draft-06: a raised floor is not dropped early", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_06, startGroup: 0n });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		await replayUpdate({ priority: 0, startGroup: 5n }).encode(sub.client.writer, Version.DRAFT_06);
		await flush();
		await replayUpdate({ priority: 0, startGroup: 1n }).encode(sub.client.writer, Version.DRAFT_06);
		await flush();
		for (const key of [1n, 2n, 3n, 4n]) {
			sub.serve(key);
			expect(await sub.servedSequence()).toBe(key);
		}
		sub.track.finish();
		sub.track.close();
		expect(await drops(sub.client.reader, Version.DRAFT_06)).toEqual([]);
	} finally {
		await sub.close();
	}
});

// An unfloored pre-06 subscribe joins at the publisher's start. SUBSCRIBE_START makes
// that group the floor: a straggler below it is dropped even though arrival-order
// serving would otherwise surface it.
test("lite draft-05: a straggler below the announced start group is not served", async () => {
	const sub = await servedSubscription();
	try {
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);

		// The publisher announced group 2 as the resolved start.
		const resp = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_05);
		if (!("start" in resp)) throw new Error("expected SUBSCRIBE_START");
		expect(resp.start.start).toBe(2n);

		// A straggler below the announced start never reaches the wire: the next
		// stream the publisher opens is group 3's.
		sub.serve(1n);
		sub.serve(3n);
		expect(await sub.servedSequence()).toBe(3n);
	} finally {
		await sub.close();
	}
});

// An explicit floor stays where it was named. SUBSCRIBE_START still reports the first
// served group, and a later group at or above the floor is delivered.
test("lite draft-05: an explicit floor still serves a group below the first one", async () => {
	const sub = await servedSubscription({ startGroup: 0n });
	try {
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);

		const resp = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_05);
		if (!("start" in resp)) throw new Error("expected SUBSCRIBE_START");
		expect(resp.start.start).toBe(2n);

		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
	} finally {
		await sub.close();
	}
});

// A relay receives the newest group first while its source still promises older groups.
// START must preserve that promise, bounded by the downstream floor and first served group.
// Lite-07 asks for the group containing time 2, which the source's start places, so no floor
// raises it: a source starting at group 0 contains time 2, and one starting past it starts the
// range there, so a group below that never goes out.
for (const version of [Version.DRAFT_05, Version.DRAFT_06, Version.DRAFT_07]) {
	for (const [source, expected] of [
		[0n, hasRanges(version) ? 0n : 2n],
		[3n, 3n],
		[9n, hasRanges(version) ? 9n : 6n],
	]) {
		test(`lite ${version}: descending delivery resolves source start ${source} at ${expected}`, async () => {
			const sub = await servedSubscription({ version, startGroup: 2n });
			try {
				hooks.receiveTrack(sub.track);
				// A lite-07 source reports where it started the time asked for.
				if (hasRanges(version)) hooks.timeStarts(sub.track, [[2n, source]]);
				hooks.startTrack(sub.track, { start: source, requested: 2n });
				hooks.answerEdge(sub.track);
				const first = expected > 6n ? expected : 6n;
				sub.serve(first);
				expect(await sub.servedSequence()).toBe(first);
				const response = await decodeSubscribeResponse(sub.client.reader, version);
				if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
				expect(response.start.start).toBe(expected);
				if (expected < first) {
					sub.serve(expected);
					expect(await sub.servedSequence()).toBe(expected);
				}
			} finally {
				await sub.close();
			}
		});
	}
}

// A relay's copy already asks from the oldest group, yet a downstream asking from time 2 asks its
// upstream for a start of its own: the oldest range starting at 6 may have expired a group at or
// before 2 that a wider reader still gets. Answered past 2, it starts at 6.
test("lite draft-07: a time start a copy's oldest range covers waits for an answer of its own", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, startGroup: 2n });
	// The relay's own reader, asking from the oldest group, which the copy's demand then starts at.
	const local = sub.track.subscribe({ ranges: [{}] });
	try {
		hooks.receiveTrack(sub.track);
		await flush();
		hooks.timeStarts(sub.track, [[0n, 6n]]);
		hooks.startTrack(sub.track, { start: 6n });
		hooks.answerEdge(sub.track);
		await flush();
		expect(hooks.requested(sub.track).asks()).toEqual([2n]);
		hooks.timeStarts(sub.track, [
			[0n, 6n],
			[2n, 6n],
		]);
		sub.serve(6n);
		expect(await sub.servedSequence()).toBe(6n);
		const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_07);
		if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
		expect(response.start.start).toBe(6n);
	} finally {
		local.close();
		await sub.close();
	}
});

// A copy whose feed start resolved before its upstream said where the live edge is resolves delivery
// with no range answered: a range following the edge waits for it. A skip given up meanwhile waits
// for that START too, since a subscriber reads none before the first. Mirrors the Rust
// `lite07_withholds_drops_until_a_range_is_answered`.
test("lite draft-07: drops wait for the first SUBSCRIBE_START", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, startGroup: 0n });
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { start: 0n });
		hooks.skipTrackGroups(sub.track, 0n, 2n);
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);
		hooks.answerEdge(sub.track);
		const first = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("start" in first)) throw new Error(`expected SUBSCRIBE_START, got ${Object.keys(first)}`);
		expect(first.start.id).toBe(0n);
		const second = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("skip" in second)) throw new Error(`expected SUBSCRIBE_SKIP, got ${Object.keys(second)}`);
		expect([second.skip.start, second.skip.end]).toEqual([0n, 2n]);
	} finally {
		await sub.close();
	}
});

// An edge answer landing after the loop last read it, while it goes on to park, still answers the
// range that waited on it, with nothing else arriving.
test("lite draft-07: an edge answered just before the loop parks answers its range", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, startGroup: 0n });
	const vouchesEdge = hooks.vouchesEdge;
	let answered: Awaited<ReturnType<typeof decodeSubscribeResponse>> | undefined;
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { start: 0n });
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
		await flush();
		void decodeSubscribeResponse(sub.client.reader, version).then(
			(msg) => {
				answered = msg;
			},
			() => {},
		);
		// The next read of the edge finds it unknown, and the answer lands right after.
		hooks.vouchesEdge = (subscriber) => {
			const known = vouchesEdge(subscriber);
			if (!known) {
				hooks.vouchesEdge = vouchesEdge;
				queueMicrotask(() => hooks.answerEdge(sub.track));
			}
			return known;
		};
		// Wakes the parked loop with nothing for this subscription.
		hooks.reportOldest(sub.track, { group: 0n });
		for (let i = 0; i < 10; i++) await flush();
		if (!answered || !("start" in answered)) throw new Error("expected SUBSCRIBE_START");
		expect(answered.start.id).toBe(0n);
	} finally {
		hooks.vouchesEdge = vouchesEdge;
		await sub.close();
	}
});

// A relay's copy its upstream told the end but never the largest position says it is unknown: the end
// names no group, and a peer holding more than an empty or lower largest takes the track for another
// one. An end with room for no other group does name it. Mirrors the Rust
// `lite07_an_end_names_no_largest`.
test.each([
	["nothing", [], 73n, "unknown"],
	["a lower group", [0n], 73n, "unknown"],
	["the final group", [0n], 1n, { position: { group: 0n, frame: 0 }, ended: true }],
] as const)("lite draft-07: an end names no largest on a copy holding %s", async (_, held, end, largest) => {
	const version = Version.DRAFT_07;
	const range = { start: { absolute: 0n, frame: 0 }, end: { absolute: 5n, frame: 0 } };
	const sub = await servedSubscription({ version, ranges: [range], received: {}, awaitsEdge: true });
	try {
		for (const key of held) sub.serve(key);
		hooks.endTrack(sub.track, { group: end, frame: 0 });
		hooks.startTrack(sub.track, { start: 0n });
		hooks.skipTrackGroups(sub.track, 1n, 6n);
		if (held.length === 0) sub.serve(0n);
		const got: Awaited<ReturnType<typeof decodeSubscribeResponse>>[] = [];
		while (!got.some((msg) => "start" in msg)) got.push(await decodeSubscribeResponse(sub.client.reader, version));
		expect(got.flatMap((msg) => ("start" in msg ? [msg.start.largest] : []))).toEqual([largest]);
	} finally {
		await sub.close();
	}
});

// On a relay's copy whose upstream placed one range and still places an older one, the placed range
// is answered and served at once. The older one is answered once placed, where it starts, below the
// range answered first. Mirrors the Rust `lite07_a_placed_range_goes_out_before_an_older_unplaced_one`.
test("lite draft-07: a placed range goes out before an older unplaced one", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		maxAge: Duration.millis(3_600_000),
		ranges: [
			{ start: { time: 1000n }, end: { time: 2000n } },
			{ start: { time: 5000n }, end: { time: 6000n } },
		],
	});
	try {
		hooks.receiveTrack(sub.track);
		// The copy still waits on its upstream's answer for the demand from 1000.
		// Its upstream subscription is still unanswered when the track finishes.
		hooks.startTrack(sub.track, { requested: 0n });
		hooks.timeStarts(sub.track, [[5000n, 5000n]]);
		sub.serve(5000n);
		const placed = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("start" in placed)) throw new Error("expected SUBSCRIBE_START");
		expect([placed.start.id, placed.start.start]).toEqual([1n, 5000n]);
		expect(await sub.servedSequence()).toBe(5000n);

		hooks.timeStarts(sub.track, [
			[1000n, 1000n],
			[5000n, 5000n],
		]);
		const older = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("start" in older)) throw new Error("expected SUBSCRIBE_START");
		expect([older.start.id, older.start.start]).toEqual([0n, 1000n]);
	} finally {
		await sub.close();
	}
});

// A relay's copy that finished holding only groups past a range's time answers that range only once
// its upstream placed the time, never empty for want of history it doesn't hold: a subscriber reads
// an empty answer as no group at or before the time. Mirrors the Rust
// `lite07_a_finished_copy_answers_a_time_only_once_placed`.
test("lite draft-07: a finished copy answers a time only once placed", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { time: 1000n } }],
	});
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { requested: 1000n });
		sub.serve(5000n);
		sub.serve(6000n);
		sub.track.finish();
		const messages: Awaited<ReturnType<typeof decodeSubscribeResponse>>[] = [];
		const reading = (async () => {
			for (;;) {
				const msg = await decodeSubscribeResponse(sub.client.reader, version);
				messages.push(msg);
				if ("start" in msg) return msg.start;
			}
		})();
		for (let i = 0; i < 20; i++) await flush();
		expect(messages.filter((msg) => "start" in msg)).toEqual([]);

		hooks.timeStarts(sub.track, [[1000n, 1000n]]);
		const start = await reading;
		expect([start.id, start.start]).toEqual([0n, 1000n]);
	} finally {
		await sub.close();
	}
});

test("lite draft-07: drops alone leave room for an older time still waiting", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		ranges: [{ start: { absolute: 10n } }, { start: { time: 6n } }],
		dropped: [[20n, 22n]],
	});
	try {
		await settle();
		const first = await decodeSubscribeResponse(sub.client.reader, version);
		expect(first).toMatchObject({ start: { id: 0n, start: 10n } });
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toHaveProperty("drop");
		sub.serve(5n);
		const older = await decodeSubscribeResponse(sub.client.reader, version);
		expect(older).toMatchObject({ start: { id: 1n, start: 5n } });
	} finally {
		await sub.close();
	}
});

test("lite draft-07: drops alone respect each range's feed boundary", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		ranges: [{}, { start: { absolute: 2n } }],
		received: {},
		reported: 9n,
	});
	try {
		hooks.startTrack(sub.track, { start: 5n, requested: 0n });
		hooks.answerEdge(sub.track);
		hooks.dropTrackGroups(sub.track, 5n, 7n, { reason: "drop" });
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			start: { id: 0n, start: 5n },
		});
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			start: { id: 1n, start: 2n },
		});
	} finally {
		await sub.close();
	}
});

// A relay's copy that placed one range from its upstream's answer, which also asked for the oldest
// group held: that range starts where the copy's feed does, so it is answered only once the copy
// knows, never at the floor delivery started from. Mirrors the Rust
// `lite07_a_range_reaching_back_waits_for_the_copys_start`.
test("lite draft-07: a range reaching back waits for the copy's start", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		maxAge: Duration.millis(3_600_000),
		ranges: [{ end: { absolute: 5501n } }, { start: { absolute: 5000n }, end: { absolute: 6001n } }],
	});
	try {
		hooks.receiveTrack(sub.track);
		// The copy still waits on its upstream's answer for the demand from the oldest group.
		hooks.startTrack(sub.track, { requested: 0n });
		hooks.timeStarts(sub.track, [[5000n, 5000n]]);
		sub.serve(5000n);
		const placed = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("start" in placed)) throw new Error("expected SUBSCRIBE_START");
		expect([placed.start.id, placed.start.start]).toEqual([1n, 5000n]);
		expect(await sub.servedSequence()).toBe(5000n);

		// Nothing answers the oldest range while the copy's feed start is unknown.
		let oldest: Awaited<ReturnType<typeof decodeSubscribeResponse>> | undefined;
		const reading = decodeSubscribeResponse(sub.client.reader, version).then((msg) => {
			oldest = msg;
		});
		for (let i = 0; i < 10; i++) await flush();
		expect(oldest).toBeUndefined();
		hooks.startTrack(sub.track, { start: 5000n, requested: 0n });
		await reading;
		if (!oldest || !("start" in oldest)) throw new Error("expected SUBSCRIBE_START");
		expect([oldest.start.id, oldest.start.start]).toEqual([0n, 5000n]);
	} finally {
		await sub.close();
	}
});

// A copy that finished before its upstream said where the feed starts answers a range from the oldest
// group at the oldest, not where another range had delivery start. Mirrors the Rust `Unstarted::start`.
test("lite draft-07: a finished copy starts an oldest range at the oldest group", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { absolute: 5000n }, end: { absolute: 6001n } }],
	});
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { start: 5000n });
		hooks.timeStarts(sub.track, [[5000n, 5000n]]);
		sub.serve(5000n);
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			start: { id: 0n, start: 5000n },
		});
		expect(await sub.servedSequence()).toBe(5000n);
		hooks.startTrack(sub.track, { requested: 0n });
		await replayUpdate({ priority: 0, ranges: [{ end: { absolute: 5501n } }], remove: [] }).encode(
			sub.client.writer,
			version,
		);
		await flush();
		sub.track.finish();
		for (;;) {
			const response = await decodeSubscribeResponse(sub.client.reader, version);
			if (!("start" in response)) continue;
			expect([response.start.id, response.start.start]).toEqual([1n, 0n]);
			break;
		}
	} finally {
		await sub.close();
	}
});

// A time before every group its upstream has left starts its range at the time, not at the lower group
// the copy's feed starts at. Mirrors the Rust `Unstarted::reach`.
test("lite draft-07: a time before every group starts its range there", async () => {
	const version = Version.DRAFT_07;
	const ranges = [{ start: { time: 10n } }, { start: { absolute: 5n } }];
	const sub = await servedSubscription({ version, ranges });
	try {
		hooks.receiveTrack(sub.track);
		hooks.timeStarts(sub.track, [[10n, undefined]]);
		// Where the other range asked, though it has no group there either.
		hooks.startTrack(sub.track, { start: 5n });
		hooks.answerEdge(sub.track);
		sub.serve(12n);
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			start: { id: 0n, start: 10n },
		});
	} finally {
		await sub.close();
	}
});

// A relay's copy whose feed starts past the only range's end answers it with no group, though no group
// ever comes to resolve delivery. Mirrors the Rust `TrackRun::resolve_held`.
test("lite draft-07: a range placed with no group is answered without one arriving", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, ranges: [{ start: { time: 10n }, end: { time: 20n } }] });
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { start: 30n, requested: 10n });
		hooks.answerEdge(sub.track);
		hooks.timeStarts(sub.track, [[10n, undefined]]);
		hooks.skipTrackGroups(sub.track, 0n, 15n);
		const response = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
		expect([response.start.id, response.start.start]).toEqual([0n, undefined]);
	} finally {
		await sub.close();
	}
});

// An update before any SUBSCRIBE_START retires the range the SUBSCRIBE carried and adds two on a
// relay's copy, whose upstream placed one of them: that one is answered at once, where it was
// placed, without waiting on the other. Mirrors the Rust
// `lite07_a_range_added_before_the_start_is_answered_once_placed`.
test("lite draft-07: a range added before the start is answered once placed", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { time: 3000n }, end: { time: 4000n } }],
	});
	try {
		hooks.receiveTrack(sub.track);
		await replayUpdate({
			priority: 0,
			ranges: [
				{ start: { time: 1000n }, end: { time: 2000n } },
				{ start: { time: 5000n }, end: { time: 6000n } },
			],
			remove: [0n],
		}).encode(sub.client.writer, version);
		await flush();
		// The copy still waits on its upstream's answer for the demand from 1000.
		hooks.startTrack(sub.track, { requested: 1000n });
		hooks.timeStarts(sub.track, [[5000n, 5000n]]);
		sub.serve(5000n);
		const placed = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("start" in placed)) throw new Error("expected SUBSCRIBE_START");
		expect([placed.start.id, placed.start.start]).toEqual([2n, 5000n]);
		expect(await sub.servedSequence()).toBe(5000n);
	} finally {
		await sub.close();
	}
});

// Reads the subscribe stream's next response in the background: `read.msg` once it arrived.
function readResponse(sub: Awaited<ReturnType<typeof servedSubscription>>, version: Version) {
	const read: { msg?: Awaited<ReturnType<typeof decodeSubscribeResponse>> } = {};
	const done = decodeSubscribeResponse(sub.client.reader, version).then((msg) => {
		read.msg = msg;
		return msg;
	});
	return { read, done };
}

// Collects the key of each group stream the publisher opens, in the background.
function collectServed(sub: Awaited<ReturnType<typeof servedSubscription>>): bigint[] {
	const served: bigint[] = [];
	void (async () => {
		for (let key = await sub.servedSequence(); key !== undefined; key = await sub.servedSequence())
			served.push(key);
	})().catch(() => {});
	return served;
}

// Runs everything pending, a few times over, so whatever the publisher would send now has gone out.
async function settle() {
	for (let i = 0; i < 20; i++) await flush();
}

// Serving a newer group gives up the older ones its live join's max age expires. One landing late is
// still answered once an update adds a range over it, served or named, since a subscriber told nothing
// of it would wait until the track ends. The last hand-out lands at each microtask of the update in turn,
// so one applied before the wire was told withdraws nothing. Mirrors the Rust
// `lite07_a_range_reopened_over_late_groups_leaves_none_unanswered`.
// Each timing has its own subscription and manual clock. Run them independently so a slow
// host doesn't have to finish the whole sweep within one test's deadline.
for (const routed of [false, true]) {
	test.each(Array.from({ length: 200 }, (_, steps) => steps))(
		`lite draft-07: a range reopened over late groups answers them (routed ${routed}, %i microtasks)`,
		async (steps) => {
			const version = Version.DRAFT_07;
			const late = [10_000n, 10_500n];
			const sub = await servedSubscription({
				version,
				routed,
				ranges: [{ start: { joined: { absolute: 9500n, frame: 0, max: 1000 } } }],
			});
			const served = collectServed(sub);
			const holes: [bigint, bigint][] = [];
			void (async () => {
				for (;;) {
					const resp = await decodeSubscribeResponseMaybe(sub.client.reader, version);
					if (!resp) return;
					const hole = given(resp);
					if (hole) holes.push([hole[1], hole[2]]);
				}
			})().catch(() => {});
			try {
				for (const key of [11_500n, 12_000n]) {
					sub.serve(key);
					await settle();
				}
				const update = new SubscribeUpdate({
					priority: 0,
					ranges: [{ start: { absolute: 9500n }, order: "ascending" }],
				}).encode(sub.client.writer, version);
				for (let i = 0; i < steps; i++) await Promise.resolve();
				sub.serve(13_000n);
				await update;
				await settle();
				for (const key of late) sub.serve(key);
				await settle();
				const silent = late.filter(
					(key) => !served.includes(key) && !holes.some(([start, end]) => start <= key && key < end),
				);
				expect(silent).toEqual([]);
			} finally {
				await sub.close();
			}
		},
	);
}

// A placed live join starts where it was placed, whatever delivery starts at, on the track's own
// publisher, with a fill handler or not, and on a relay's copy: the groups from there its max already
// expired are named old, so no group in the range goes unnamed. Mirrors the Rust
// `lite07_a_joined_start_names_the_groups_its_max_expired`.
test.each([
	[false, false],
	[true, false],
	[false, true],
])("lite-07 a joined start names the groups its max expired (fills=%p received=%p)", async (fills, received) => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		pending: true,
		ranges: [{ start: { joined: { absolute: 1n, frame: 0, max: 1000 } } }],
	});
	try {
		// Groups 1..4 are 5 s behind the last two; group 4 may still reach up to them.
		await sub.accept([1n, 2n, 3n, 4n, 5004n, 5005n], undefined, (track) => {
			if (received) {
				hooks.receiveTrack(track);
				hooks.dropAnchors(track);
				hooks.startTrack(track, { start: 1n });
				hooks.answerEdge(track);
			}
		});
		using requests = fills ? sub.track.requests() : undefined;
		void (async () => {
			// The store lacks whatever the cache does.
			for (let fill = await requests?.requestedFill(); fill; fill = await requests?.requestedFill()) fill.close();
		})().catch(() => {});
		const served = collectServed(sub);
		const old: [bigint, bigint][] = [];
		const starts: [bigint, bigint | undefined][] = [];
		const named = (key: bigint) => old.some(([start, end]) => start <= key && key < end);
		while (starts.length === 0 || ![1n, 2n, 3n].every(named)) {
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if ("start" in resp) starts.push([resp.start.id, resp.start.start]);
			if ("old" in resp) old.push([resp.old.start, resp.old.end]);
		}
		expect(starts).toEqual([[0n, 1n]]);
		await settle();
		expect(served.sort()).toEqual([4n, 5004n, 5005n]);
	} finally {
		await sub.close();
	}
});

// A bounded join names only the groups in its own range old: those past its end, before another range
// starts, are in neither.
test("lite-07 a bounded join names no group past its end", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		pending: true,
		ranges: [
			{ start: { joined: { absolute: 10n, frame: 0, max: 1000 } }, end: { absolute: 20n } },
			{ start: { joined: { absolute: 5000n, frame: 0, max: 1000 } } },
		],
	});
	try {
		await sub.accept([15n, 5000n, 9000n]);
		using requests = sub.track.requests();
		void (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) fill.close();
		})().catch(() => {});
		const old: [bigint, bigint][] = [];
		void (async () => {
			for (;;) {
				const resp = await decodeSubscribeResponse(sub.client.reader, version);
				if ("old" in resp) old.push([resp.old.start, resp.old.end]);
			}
		})().catch(() => {});
		await settle();
		await settle();
		expect(old.some(([start, end]) => start <= 10n && end > 10n)).toBe(true);
		expect(old.filter(([start, end]) => start < 5000n && end > 20n)).toEqual([]);
	} finally {
		await sub.close();
	}
});

// A bounded placed join over history the publisher skipped starts where it was placed, though delivery
// starts past its end at another range, so the skip is named and the one-shot SUBSCRIBE closes at once
// rather than wait for the track to end. Mirrors the Rust
// `lite07_a_joined_range_below_delivery_names_its_skips`.
test("lite-07 a joined range below delivery names its skips", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		pending: true,
		ranges: [
			{ start: { joined: { absolute: 0n, frame: 0, max: null } }, end: { absolute: 5n } },
			{ start: { absolute: 6n }, end: { absolute: 7n } },
		],
	});
	try {
		sub.client.writer.close();
		await sub.accept([5n, 6n], undefined, (track) => hooks.skipTrackGroups(track, 0n, 5n));
		const served = collectServed(sub);
		const starts: [bigint, bigint | undefined][] = [];
		const holes: unknown[] = [];
		// Up to the FIN, with the track still live.
		for (;;) {
			const resp = await decodeSubscribeResponseMaybe(sub.client.reader, version);
			if (!resp) break;
			if ("start" in resp) starts.push([resp.start.id, resp.start.start]);
			const hole = given(resp);
			if (hole) holes.push(hole);
		}
		expect(starts).toEqual([
			[0n, 0n],
			[1n, 6n],
		]);
		expect(holes).toEqual([["skip", 0n, 5n]]);
		await settle();
		expect(served).toEqual([6n]);
	} finally {
		await sub.close();
	}
});

// A live join placed past a group does not cover it, so another range's Position end still cuts that
// group: whether the join was placed by its subscriber or by this hop, or past its own end. Mirrors the Rust
// `lite07_a_join_placed_past_a_group_leaves_its_stop`.
test.each([
	["joined", { joined: { absolute: 3n, frame: 0, max: null } }],
	["latest", { live: { latest: true, max: null } }],
	["empty", { live: { latest: true, max: null } }],
] as const)("lite-07 a join placed past a group leaves its stop (%s)", async (placed, start) => {
	const join = placed === "empty" ? { start, end: { absolute: 2n, frame: 2 } } : { start };
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		frames: ["a", "b"],
		prefill: [1n, 2n, 3n],
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { absolute: 1n }, end: { absolute: 2n, frame: 1 } }, join],
	});
	try {
		const served = [await sub.servedGroup(), await sub.servedGroup()];
		if (placed !== "empty") served.push(await sub.servedGroup());
		expect(served.find((group) => group?.key === 2n)).toMatchObject({ payloads: ["a"], end: undefined });
		if (placed === "empty") return;
		expect(served.find((group) => group?.key === 3n)).toMatchObject({ payloads: ["a", "b"] });
	} finally {
		await sub.close();
	}
});

// A live join placed past its own Position end covers no group, so it cuts none: a group in flight for
// the range it replaced goes on to its GROUP_END. While the join waits to be placed, as on a relay whose
// upstream has yet to say where the live edge is, it stops nothing either, but it has no max age
// of its own until then, so the newer group that places it expires group 2 as Old. Mirrors the Rust
// `lite07_a_join_placed_past_its_end_cuts_no_group`.
test.each([false, true])("lite-07 a join placed past its end cuts no group (waits=%p)", async (waits) => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { absolute: 2n }, end: { absolute: 3n } }],
	});
	try {
		if (waits) {
			hooks.receiveTrack(sub.track);
			hooks.awaitEdge(sub.track);
		}
		const group = hooks.createEmpty(sub.track, 2n);
		group.writeFrame(textFrame("a", Timestamp.fromMillis(2)));
		const served = sub.servedGroup().catch((err: unknown) => err);
		await settle();
		if (!waits) sub.serve(3n);
		await replayUpdate({
			priority: 0,
			ranges: [{ start: { live: { latest: true, max: null } }, end: { absolute: 2n, frame: 1 } }],
			remove: [0n],
		}).encode(sub.client.writer, version);
		await settle();
		group.writeFrame(textFrame("b", Timestamp.fromMillis(2)));
		await settle();
		if (waits) {
			sub.serve(3n);
			hooks.reportLatest(sub.track, {});
			hooks.answerEdge(sub.track);
			await settle();
		}
		group.writeFrame(textFrame("c", Timestamp.fromMillis(2)));
		group.finishAt(3n);
		if (waits) expect(await served).toMatchObject({ code: StreamCode.Old });
		else expect(await served).toMatchObject({ key: 2n, payloads: ["a", "b", "c"], end: 3n });
		for (;;) {
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if (!("start" in resp) || resp.start.id !== 1n) continue;
			expect(resp.start.start).toBeUndefined();
			break;
		}
	} finally {
		await sub.close();
	}
});

// A join still waiting to be placed may cover a group, so another range's stop waits for it, and cuts
// the group in flight once the join lands past it, with no update to say so. Mirrors the Rust
// `lite07_a_stop_waits_for_a_join_to_be_placed`.
test("lite-07 a stop waits for a join to be placed", async () => {
	const sub = await servedSubscription({
		version: Version.DRAFT_07,
		maxAge: Duration.millis(3_600_000),
		received: { start: 0n },
		awaitsEdge: true,
		ranges: [
			{ start: { absolute: 2n }, end: { absolute: 2n, frame: 1 } },
			{ start: { live: { latest: true, max: null } } },
		],
	});
	try {
		const group = hooks.createEmpty(sub.track, 2n);
		group.writeFrame(textFrame("a", Timestamp.fromMillis(2)));
		let ended = false;
		const served = sub.servedGroup().then((group) => {
			ended = true;
			return group;
		});
		await settle();
		expect(ended).toBe(false);
		sub.serve(3n);
		hooks.reportLatest(sub.track, {});
		hooks.answerEdge(sub.track);
		expect(await served).toMatchObject({ key: 2n, payloads: ["a"], end: undefined });
	} finally {
		await sub.close();
	}
});

// What a relay's copy of a track with `maxAge` seconds, holding group 4000 alone, tells a reader of `ranges`
// it gave up of groups 0 and 2000: a live reader asking `judged` seconds had the upstream name them in
// SUBSCRIBE_OLD.
async function toldOfAnother(maxAge: number, judged: number, ranges: WireRange[], verdicts?: DropRun[]) {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		maxAge: Duration.secs(maxAge),
		received: { start: 0n },
		ranges,
		givenUp: verdicts ?? [
			{ start: 0n, end: 1n, ...staleHole(judged * 1000) },
			{ start: 1n, end: 2000n, reason: "skip" },
			{ start: 2000n, end: 2001n, ...staleHole(judged * 1000) },
			{ start: 2001n, end: 4000n, reason: "skip" },
		],
		prefill: [4000n],
	});
	const told: [bigint, bigint, number | undefined][] = [];
	void (async () => {
		for (;;) {
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if ("old" in resp) told.push([resp.old.start, resp.old.end, resp.old.maxAge]);
			if ("drop" in resp) told.push([resp.drop.start, resp.drop.end, undefined]);
		}
	})().catch(() => {});
	try {
		// The upstream names its largest, without which no start is answered.
		hooks.reportLatest(sub.track, {});
		hooks.answerEdge(sub.track);
		await settle();
		return told;
	} finally {
		await sub.close();
	}
}

const joinedAtZero = (max: number | null): WireRange => ({ start: { joined: { absolute: 0n, frame: 0, max } } });
const history: WireRange = { start: { absolute: 0n } };
const live: WireRange = { start: { live: { latest: false, max: 3000 } } };

// A verdict past the publisher's max age settles every reader, so one a narrower reader left cached is
// named by the max age this reader asked. No max age outlasts the history range, nor a join without one,
// so theirs is a drop. Mirrors the Rust `lite07_a_cached_verdict_names_the_max_age_each_reader_asked`.
test.each<[string, number, number, WireRange[], number | undefined]>([
	["a live join beside history", 0, 1, [live, history], undefined],
	["a placed join beside history", 0, 1, [joinedAtZero(3000), history], undefined],
	["a wider join", 0, 1, [joinedAtZero(3000)], 3000],
	["a wider join past a max age of 1s", 1, 2, [joinedAtZero(5000)], 5000],
	["a join without a max age", 0, 1, [joinedAtZero(null)], undefined],
	["history", 0, 1, [history], undefined],
	// No wider than the reader it was judged for: as the upstream named it.
	["a narrower join", 0, 2, [joinedAtZero(1000)], 2000],
])("lite-07 a cached verdict names the max age %s asked", async (_, maxAge, judged, ranges, named) => {
	expect(await toldOfAnother(maxAge, judged, ranges)).toEqual([
		[0n, 1n, named],
		[2000n, 2001n, named],
	]);
});

// Mirrors the Rust `lite07_a_cached_verdict_is_cut_where_the_max_age_asked_changes`.
test("lite-07 a cached verdict is cut where the max age asked changes", async () => {
	const ranges: WireRange[] = [joinedAtZero(3000), { ...history, end: { absolute: 1000n } }];
	expect(await toldOfAnother(0, 1, ranges, [{ start: 0n, end: 4000n, ...staleHole(1000) }])).toEqual([
		[0n, 1000n, undefined],
		[1000n, 4000n, 3000],
	]);
});

// A cached verdict below the publisher's max age proves nothing to a wider reader, who is told nothing and
// asks upstream. Mirrors the Rust `lite07_a_cached_verdict_within_the_max_age_leaves_a_wider_reader_asking`.
test("lite-07 a cached verdict within the max age leaves a wider reader asking", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		maxAge: Duration.secs(5),
		received: { start: 0n },
		ranges: [joinedAtZero(3000)],
		givenUp: [{ start: 0n, end: 1n, ...staleHole(1000) }],
		prefill: [4000n],
	});
	try {
		using requests = sub.track.requests();
		const { read, done } = readResponse(sub, version);
		done.catch(() => {});
		const fill = defined(await requests.requestedFill());
		expect(fill.start).toBe(0n);
		await settle();
		expect(read.msg === undefined || "start" in read.msg).toBe(true);
	} finally {
		await sub.close();
	}
});

// A front names a verdict it queued before its reader widened by what the reader asks now. Mirrors the Rust
// `a_front_names_a_queued_verdict_by_the_widened_max_age`.
test("a front names a queued verdict by the widened max age", async () => {
	const broadcast = new BroadcastProducer();
	const front = new Front();
	front.serve(broadcast.consume());
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: Duration.ZERO }));
	hooks.receiveTrack(track);
	const join = (secs: number) => ({ ranges: [{ start: { live: { min: null, max: Duration.secs(secs) } } }] });
	const reader = front.consumer.track("video").subscribe(join(1));
	await settle();
	hooks.startTrack(track, { start: 0n });
	for (const key of [0n, 2000n]) hooks.dropTrackGroups(track, key, key + 1n, staleHole(1000));
	const group = hooks.createEmpty(track, 4000n);
	group.writeFrame(textFrame("hello", Timestamp.fromMillis(4000)));
	group.finish();
	await settle();
	expect(hooks.tryDrop(reader)).toMatchObject({ start: 0n, end: 1n, maxAge: 1000 });
	reader.update(join(3));
	expect(hooks.tryDrop(reader)).toMatchObject({ start: 2000n, end: 2001n, maxAge: 3000 });
	reader.close();
	front.consumer.close();
	broadcast.close();
});

// A wire fetch asks again for a group whose live copy failed, whatever that copy's subscription said of
// it, and settles on the OLD its own recovery brings back when the publisher never skipped it.
test("a wire fetch settles on its recovery's OLD, not the lost live copy's", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: Duration.ZERO }));
	hooks.receiveTrack(track);
	using requests = track.requests();
	const live = track.subscribe();
	await settle();
	hooks.startTrack(track, { start: 0n });
	const failed = hooks.createEmpty(track, 1n);
	failed.writeFrame(textFrame("failed", Timestamp.fromMillis(1)));
	await settle();
	hooks.abortGroup(failed, new StreamError(StreamCode.Old));
	hooks.dropTrackGroups(track, 1n, 2n, staleHole(0));
	const next = hooks.createEmpty(track, 4000n);
	next.writeFrame(textFrame("next", Timestamp.fromMillis(4000)));
	next.finish();
	await settle();

	const reader = track.subscribe({ ranges: [{ start: 1n, end: 1n }] });
	hooks.fetches(reader, true);
	await settle();
	expect(hooks.tryDrop(reader)).toBeUndefined();
	const reading = reader.recvGroup();
	reading.catch(() => {});
	const fill = defined(await requests.requestedFill());
	expect(fill).toMatchObject({ start: 1n, end: 2n });
	expect(hooks.tryDrop(reader)).toBeUndefined();
	// As a recovery's SUBSCRIBE_OLD lands: recorded on the copy, then refused to the fill.
	hooks.dropTrackGroups(track, 1n, 2n, staleHole(1000));
	fill.refuseGroups(1n, 2n, new StreamError(StreamCode.Old));
	await settle();
	expect(hooks.tryDrop(reader)).toMatchObject({ start: 1n, end: 2n, reason: "old" });
	reader.close();
	live.close();
	broadcast.close();
});

// A live reader keeps the complete OLD verdict even when the run spans a failed live copy.
test("a live reader preserves a received OLD run", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: Duration.ZERO }));
	hooks.receiveTrack(track);
	const reader = track.subscribe({
		ranges: [{ start: { live: { min: null, max: Duration.millis(1000) } } }],
	});
	await settle();
	hooks.startTrack(track, { start: 0n });
	const failed = hooks.createEmpty(track, 1n);
	failed.writeFrame(textFrame("failed", Timestamp.fromMillis(1)));
	await settle();
	hooks.abortGroup(failed, new StreamError(StreamCode.Cancel));
	hooks.dropTrackGroups(track, 0n, 3n, staleHole(1000));
	await settle();
	expect(hooks.tryDrop(reader)).toMatchObject({ start: 0n, end: 3n, maxAge: 1000 });
	reader.close();
	broadcast.close();
});

// A copy whose source has yet to say where its feed starts serves each lite-07 group as it lands,
// rather than hold the first one and the cursor behind it until the source answers. Mirrors the
// Rust `lite07_serves_groups_before_the_source_says_where_its_feed_starts`.
test("lite draft-07: serves groups before the source says where its feed starts", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, ranges: [{}] });
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, {});
		const served = collectServed(sub);
		const next = readResponse(sub, version);
		sub.serve(5n);
		await settle();
		sub.serve(6n);
		await settle();
		expect(served).toEqual([5n, 6n]);
		expect(next.read.msg).toBeUndefined();

		hooks.startTrack(sub.track, { start: 5n });
		hooks.answerEdge(sub.track);
		const start = await next.done;
		if (!("start" in start)) throw new Error("expected SUBSCRIBE_START");
		expect([start.start.id, start.start.start]).toEqual([0n, 5n]);
	} finally {
		await sub.close();
	}
});

// A time start a relay's copy has yet to place, added by an update beside a range starting later,
// is served from the group its upstream places it in, though that group starts below the time.
// Mirrors the Rust `lite07_an_unplaced_time_start_serves_the_group_below_its_time`.
// SKIP is one group's verdict, so a read of the whole subscription failing with it resets the stream
// with another code: a peer would otherwise take every other group open on it as never produced.
test("lite draft-07: a read failing with SKIP resets the subscription without it", async () => {
	const version = Version.DRAFT_07;
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const sub = await servedSubscription({ version, prefill: [1000n], ranges: [{ start: { absolute: 1000n } }] });
	const requests = sub.track.requests();
	try {
		// Before every group held, so the handler is asked for the time.
		await replayUpdate({ priority: 0, ranges: [{ start: { time: 500n } }] }).encode(sub.client.writer, version);
		const fill = defined(await requests.requestedFill());
		fill.refuseGroups(fill.start, fill.end, new StreamError(StreamCode.Skip));
		fill.close();
		await expect(sub.client.reader.closed).rejects.toMatchObject({ code: StreamCode.Internal });
	} finally {
		warn.mockRestore();
		requests.close();
		await sub.close();
	}
});

test("lite draft-07: an unplaced time start serves the group below its time", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { time: 2000n } }],
	});
	try {
		hooks.receiveTrack(sub.track);
		hooks.answerEdge(sub.track);
		hooks.startTrack(sub.track, { start: 0n });
		hooks.timeStarts(sub.track, [[2000n, 2000n]]);
		const served = collectServed(sub);
		sub.serve(1000n);
		sub.serve(2000n);
		await settle();
		expect(served).toEqual([2000n]);

		await replayUpdate({ priority: 0, ranges: [{ start: { time: 5000n } }] }).encode(sub.client.writer, version);
		await settle();
		await replayUpdate({ priority: 0, ranges: [{ start: { time: 1500n } }] }).encode(sub.client.writer, version);
		await settle();
		hooks.timeStarts(sub.track, [
			[2000n, 2000n],
			[1500n, 1000n],
		]);
		await settle();
		expect(served).toEqual([2000n, 1000n]);
	} finally {
		await sub.close();
	}
});

// A track that ends before its first group answers every range with its SUBSCRIBE_END at group 0,
// so none is left waiting on a start no group will resolve, and a later FIN closes the
// subscription, on a relay's copy whose source answered too. Mirrors the Rust
// `lite07_an_empty_finished_track_leaves_no_range_waiting`.
for (const copy of [false, true]) {
	test(`lite draft-07: an empty finished ${copy ? "copy" : "track"} leaves no range waiting`, async () => {
		const version = Version.DRAFT_07;
		const sub = await servedSubscription({ version, ranges: [{ start: { time: 1000n } }] });
		try {
			if (copy) {
				hooks.receiveTrack(sub.track);
				hooks.startTrack(sub.track, { start: 0n });
			}
			await settle();
			const next = readResponse(sub, version);
			sub.track.finish();
			await settle();
			const end = next.read.msg;
			if (!end || !("end" in end)) throw new Error(`expected SUBSCRIBE_END, got ${end && Object.keys(end)}`);
			expect(end.end.group).toBe(0n);

			sub.client.writer.close();
			let fin = false;
			void decodeSubscribeResponseMaybe(sub.client.reader, version).then((msg) => {
				fin = msg === undefined;
			});
			await settle();
			expect(fin).toBe(true);
		} finally {
			await sub.close();
		}
	});
}

// A range following the live edge on a copy that ended before this hop learned the edge is still
// answered once the track finishes, and the drop withheld for that first answer goes out after it.
// Mirrors the Rust `lite07_a_finished_track_answers_a_live_range_and_its_withheld_drops`.
test("lite draft-07: a finished track answers a live range and its withheld drops", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, ranges: [{}] });
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { start: 0n });
		const served = collectServed(sub);
		const next = readResponse(sub, version);
		sub.serve(0n);
		hooks.dropTrackGroups(sub.track, 1n, 2n, { reason: "old" });
		await settle();
		expect(served).toEqual([0n]);
		expect(next.read.msg).toBeUndefined();

		sub.track.finishAt({ group: 2n, frame: 0 });
		const start = await next.done;
		if (!("start" in start)) throw new Error(`expected SUBSCRIBE_START, got ${Object.keys(start)}`);
		expect([start.start.id, start.start.start]).toEqual([0n, 0n]);
		const drop = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("drop" in drop)) throw new Error(`expected SUBSCRIBE_DROP, got ${Object.keys(drop)}`);
		expect([drop.drop.start, drop.drop.end]).toEqual([1n, 2n]);
	} finally {
		await sub.close();
	}
});

// An unjudged OLD drop held, while delivery is unresolved or for the first SUBSCRIBE_START, names no
// wider a max age than the narrowest the subscription asked while it was held: a widening since never
// judged it. Mirrors the Rust `lite07_a_held_unjudged_drop_keeps_the_narrowest_max_age`.
const heldOldCases = [
	[100, 1000, { old: { start: 1n, end: 2n, maxAge: 100 } }],
	[Number.MAX_SAFE_INTEGER, null, { old: { start: 1n, end: 2n, maxAge: Number.MAX_SAFE_INTEGER } }],
	[null, 100, { drop: { start: 1n, end: 2n } }],
] as const;
for (const resolved of [true, false]) {
	test.each(heldOldCases)(`lite-07: held OLD %s (resolved ${resolved})`, async (max, nextMax, verdict) => {
		const version = Version.DRAFT_07;
		const sub = await servedSubscription({ version, ranges: [{ start: liveAnchor(max) }] });
		try {
			hooks.receiveTrack(sub.track);
			// Resolved, the drop waits for the first START, which the unknown edge holds back; unresolved,
			// it waits for delivery to resolve.
			hooks.startTrack(sub.track, resolved ? { start: 0n } : {});
			const next = readResponse(sub, version);
			sub.serve(0n);
			hooks.dropTrackGroups(sub.track, 1n, 2n, { reason: "old" });
			await settle();
			expect(next.read.msg).toBeUndefined();

			const before = sub.track.subscription.peek();
			await new SubscribeUpdate({
				priority: 0,
				ranges: [],
				retune: [[0n, { priority: 0, order: "descending", max: nextMax }]],
			}).encode(sub.client.writer, version);
			while (sub.track.subscription.peek() === before) await sub.track.subscription.changed();
			if (!resolved) hooks.startTrack(sub.track, { start: 0n });
			sub.track.finishAt({ group: 2n, frame: 0 });
			const start = await next.done;
			if (!("start" in start)) throw new Error(`expected SUBSCRIBE_START, got ${Object.keys(start)}`);
			expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject(verdict);
		} finally {
			await sub.close();
		}
	});
}

test.each([false, true])("lite draft-07: a queued OLD keeps its Max Age (started %s)", async (started) => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, ranges: [within(100)] });
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { start: 0n });
		if (started) {
			sub.serve(0n);
			hooks.answerEdge(sub.track);
			expect(await sub.servedSequence()).toBe(0n);
			expect(await decodeSubscribeResponse(sub.client.reader, version)).toHaveProperty("start");
		}

		const reset = sub.stall(true);
		const group = hooks.createEmpty(sub.track, 1n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(1)));
		expect(await sub.servedHeader()).toBe(1n);

		// Park the response loop while the group stream and the update reader keep running.
		const parked = sub.hold();
		if (started) hooks.dropTrackGroups(sub.track, 2n, 3n, { reason: "drop" });
		else hooks.answerEdge(sub.track);
		await parked;
		hooks.abortGroup(group, new StreamError(StreamCode.Old));
		expect(toStreamCode(fromTransport(await reset))).toBe(StreamCode.Old);
		await settle();

		const before = sub.track.subscription.peek();
		await new SubscribeUpdate({
			priority: 0,
			ranges: [],
			retune: [[0n, { priority: 0, order: "descending", max: 1000 }]],
		}).encode(sub.client.writer, version);
		while (sub.track.subscription.peek() === before) await sub.track.subscription.changed();

		sub.release();
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toHaveProperty(started ? "drop" : "start");
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			old: { start: 1n, end: 2n, maxAge: 100 },
		});
	} finally {
		await sub.close();
	}
});

// A live join starts at the oldest group held, so a rendition switched back to owes a verdict on all
// it sent before. One message each would cost the publisher a burst that grows with its history.
test("lite-07: a live join names the expired history once, in one OLD", async () => {
	const version = Version.DRAFT_07;
	const span = 100n;
	const prefill = Array.from({ length: 50 }, (_, i) => BigInt(i) * span);
	const sub = await servedSubscription({ version, ranges: [within(250)], prefill, span });
	try {
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({ start: { start: 0n } });
		// Up to the first group the join's max age leaves fresh.
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			old: { start: 0n, end: 4600n, maxAge: 250 },
		});

		// Nothing else was named: the next message is the drop given up now.
		const next = 50n * span;
		sub.serve(next + 1n);
		hooks.dropTrackGroups(sub.track, next, next + 1n, { reason: "drop" });
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			drop: { start: next, end: next + 1n },
		});
	} finally {
		await sub.close();
	}
});

// The verdict names a max age only where a live join asked a finite one: past the track's own, what
// history or an unlimited join reads is dropped. Mirrors the Rust
// `lite07_names_groups_past_publisher_max_age_by_the_joins_covering_them`.
test.each<[string, WireRange[], ReturnType<typeof given>[]]>([
	["history", [{}], [["drop", 0n, 2n]]],
	["an unlimited join", [{ start: liveAnchor(null) }], [["drop", 0n, 2n]]],
	["a finite join", [within(5000)], [["old", 0n, 2n]]],
	[
		"history beside a finite join",
		[{ start: { absolute: 0n }, end: { absolute: 1n } }, within(5000)],
		[
			["drop", 0n, 1n],
			["old", 1n, 2n],
		],
	],
])("lite-07: a group past Publisher Max Age is named for %s", async (_name, ranges, expected) => {
	const version = Version.DRAFT_07;
	const prefill = [0n, 1n, 2n, 10_000n];
	const sub = await servedSubscription({ version, ranges, prefill, maxAge: Duration.millis(1000) });
	try {
		const named: ReturnType<typeof given>[] = [];
		while (named.length < expected.length) {
			const resp = await decodeSubscribeResponse(sub.client.reader, version);
			if ("start" in resp) continue;
			if ("old" in resp) expect(resp.old.maxAge).toBe(5000);
			named.push(given(resp));
		}
		expect(named).toEqual(expected);
	} finally {
		await sub.close();
	}
});

// A drop names the span of the group it gives up, but not the starts inside it told already: each
// is named once, whether the join gives the group up unread or while its stream waits for credit.
// Mirrors the Rust `lite07_a_widened_drop_leaves_out_what_was_told`.
const toldInside: [string, [bigint, bigint], [bigint, bigint][]][] = [
	[
		"middle",
		[12n, 14n],
		[
			[10n, 12n],
			[14n, 20n],
		],
	],
	["tail", [15n, 20n], [[10n, 15n]]],
	[
		"start",
		[11n, 13n],
		[
			[10n, 11n],
			[13n, 20n],
		],
	],
];
for (const from of ["unread", "waiting"] as const) {
	test.each(toldInside)(
		`lite-07: a widened drop leaves out a told %s (${from})`,
		async (_name, [start, end], rest) => {
			const version = Version.DRAFT_07;
			const sub = await servedSubscription({ version, ranges: [within(100)], prefill: [0n] });
			try {
				expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
					start: { start: 0n },
				});
				expect(await sub.servedSequence()).toBe(0n);
				hooks.dropTrackGroups(sub.track, start, end, { reason: "drop" });
				expect(given(await decodeSubscribeResponse(sub.client.reader, version))).toEqual(["drop", start, end]);

				// Whole, and behind the live edge before it was read or before its stream opened.
				if (from === "unread") sub.serve(1000n);
				else sub.quic.createUnidirectionalStream = () => new Promise(() => undefined);
				const group = hooks.createEmpty(sub.track, 10n);
				group.writeFrame(textFrame("x", Timestamp.fromMillis(10)));
				group.finishAt(20n);
				if (from === "waiting") {
					await settle();
					sub.serve(1000n);
				}
				for (const [first, last] of rest) {
					expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
						old: { start: first, end: last, maxAge: 100 },
					});
				}

				// Nothing else was named: the next message is the drop given up now.
				hooks.dropTrackGroups(sub.track, 2000n, 2001n, { reason: "drop" });
				expect(given(await decodeSubscribeResponse(sub.client.reader, version))).toEqual([
					"drop",
					2000n,
					2001n,
				]);
			} finally {
				await sub.close();
			}
		},
	);
}

// A reset may lose the GROUP_END it follows, so the starts that told are named again with the group.
test("lite-07: a group whose lost stream sent GROUP_END is named whole", async () => {
	using clock = manual();
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({ version, ranges: [within(100)], reliable: "plain" });
	try {
		sub.reliable.acked = false;
		sub.reliable.fin = false;
		const group = hooks.createEmpty(sub.track, 2n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(2)));
		group.finishAt(6n);
		expect(await sub.servedHeader()).toBe(2n);
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toHaveProperty("start");
		await settle();
		sub.reliable.fin = true;

		sub.serve(1000n);
		await clock.advance(Duration.millis(100));
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			old: { start: 2n, end: 6n, maxAge: 100 },
		});
	} finally {
		await sub.close();
	}
});

// The groups that history holds are given up unread, so copying each would hold the publisher's thread
// for longer the more it sent before.
test("lite-07: a live join copies none of the expired history", async () => {
	const probe = hooks.createEmpty(defined(new BroadcastProducer().createTrack("video")), 0n);
	const mirror = spyOn(Object.getPrototypeOf(probe) as GroupProducer, "mirror");
	const version = Version.DRAFT_07;
	const span = 100n;
	const prefill = Array.from({ length: 50 }, (_, i) => BigInt(i) * span);
	const sub = await servedSubscription({ version, ranges: [within(250)], prefill, span });
	try {
		await decodeSubscribeResponse(sub.client.reader, version);
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
			old: { start: 0n, end: 4600n },
		});
		// The four its max age leaves fresh.
		expect(mirror.mock.calls.filter(([options]) => options?.frames !== false)).toHaveLength(4);
	} finally {
		mirror.mockRestore();
		await sub.close();
	}
});

const heldOutcomes = ["unjudged OLD", "judged OLD", "GROUP_END cut"] as const;
test.each(heldOutcomes)("lite-07: a held OLD keeps the shared Max Age (%s)", async (outcome) => {
	using clock = manual();
	const version = Version.DRAFT_07;
	const cut = outcome === "GROUP_END cut";
	const sub = await servedSubscription({ version, ranges: [within(1000)], reliable: cut });
	const retune = async (max: number) => {
		const before = sub.track.subscription.peek();
		await new SubscribeUpdate({
			priority: 0,
			ranges: [],
			retune: [[0n, { priority: 0, order: "descending", max }]],
		}).encode(sub.client.writer, version);
		while (sub.track.subscription.peek() === before) await sub.track.subscription.changed();
	};
	const open = async (key: bigint) => {
		const reset = sub.stall(true);
		const group = hooks.createEmpty(sub.track, key);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(key))));
		expect(await sub.servedHeader()).toBe(key);
		return { group, reset };
	};
	const fail = async ({ group, reset }: Awaited<ReturnType<typeof open>>) => {
		hooks.abortGroup(group, new StreamError(StreamCode.Old));
		expect(toStreamCode(fromTransport(await reset))).toBe(StreamCode.Old);
		await settle();
	};
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { start: 0n });
		const first = await open(1n);
		const second = cut ? undefined : await open(2n);
		if (cut) {
			// Leave the FIN after GROUP_END unacknowledged so the reset cuts the span.
			sub.reliable.acked = false;
			sub.reliable.fin = false;
			const group = hooks.createEmpty(sub.track, 2n);
			group.writeFrame(textFrame("x", Timestamp.fromMillis(2)));
			group.finishAt(4n);
			expect(await sub.servedHeader()).toBe(2n);
			await settle();
			sub.reliable.fin = true;
		}
		const parked = sub.hold();
		hooks.answerEdge(sub.track);
		await parked;
		await fail(first);
		await retune(100);
		if (outcome === "unjudged OLD") {
			await fail(defined(second));
		} else {
			sub.serve(cut ? 4n : 3n);
			await clock.advance(Duration.millis(100));
			if (!cut) expect(toStreamCode(fromTransport(await defined(second).reset))).toBe(StreamCode.Old);
			await settle();
			if (cut) {
				expect(sub.reliable.resets).toEqual([
					{ code: StreamCode.Old },
					{ offset: await headerSize(version, 2n), code: StreamCode.Old },
				]);
			}
		}
		await retune(1000);
		sub.release();
		expect(await decodeSubscribeResponse(sub.client.reader, version)).toHaveProperty("start");
		if (cut) {
			expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
				skip: { start: 3n, end: 4n },
			});
		}
		for (const start of cut ? [1n] : [1n, 2n]) {
			expect(await decodeSubscribeResponse(sub.client.reader, version)).toMatchObject({
				old: { start, end: start + 1n, maxAge: 100 },
			});
		}
	} finally {
		await sub.close();
	}
});

// A relay's group stream can beat the upstream START on its own stream. Resolving from that
// group would give up the backlog the START still promises, so the START waits for it, holding the
// first group before lite-07.
for (const version of [Version.DRAFT_06, Version.DRAFT_07]) {
	test(`lite ${version}: START waits for the upstream START before resolving`, async () => {
		const sub = await servedSubscription({ version, startGroup: 2n });
		try {
			hooks.receiveTrack(sub.track);
			hooks.startTrack(sub.track, { requested: 2n });
			sub.serve(6n);
			await flush();
			if (hasRanges(version)) hooks.timeStarts(sub.track, [[2n, 3n]]);
			hooks.startTrack(sub.track, { start: 3n, requested: 2n });
			hooks.answerEdge(sub.track);
			const response = await decodeSubscribeResponse(sub.client.reader, version);
			if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
			expect(response.start.start).toBe(3n);
			expect(await sub.servedSequence()).toBe(6n);
		} finally {
			await sub.close();
		}
	});

	// A track that closes never gets its START, so the held group must not wait for it.
	test(`lite ${version}: a closed source releases the START it was waiting for`, async () => {
		const sub = await servedSubscription({ version, startGroup: 2n });
		try {
			hooks.receiveTrack(sub.track);
			hooks.startTrack(sub.track, { requested: 2n });
			sub.serve(6n);
			await flush();
			sub.track.finish();
			sub.track.close();
			const response = await decodeSubscribeResponse(sub.client.reader, version);
			if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
			expect(await sub.servedSequence()).toBe(6n);
		} finally {
			await sub.close();
		}
	});
}

// A subscription that ends while a group waits for the START has no one to read it, so the
// held group is closed, not left for a relay to keep reading upstream. Lite-07 holds none: it serves
// each group as it lands.
test("lite draft-06: a subscription ending before the upstream START closes the group it held", async () => {
	const version = Version.DRAFT_06;
	const sub = await servedSubscription({ version, startGroup: 2n });
	const closed: bigint[] = [];
	const close = GroupConsumer.prototype.close;
	const spy = spyOn(GroupConsumer.prototype, "close").mockImplementation(function (this: GroupConsumer) {
		closed.push(this.start);
		close.call(this);
	});
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { requested: 2n });
		sub.serve(6n);
		await flush();
		expect(closed).not.toContain(6n);

		sub.client.close();
		await sub.serving;
		expect(closed).toContain(6n);
	} finally {
		spy.mockRestore();
		await sub.close();
	}
});

for (const skipped of ["skipped", "stale"] as const) {
	test(`lite draft-06: START advances past a ${skipped} group from the source`, async () => {
		const sub = await servedSubscription({
			version: Version.DRAFT_06,
			startGroup: 5n,
			maxAge: skipped === "stale" ? Duration.millis(0) : undefined,
		});
		try {
			hooks.receiveTrack(sub.track);
			hooks.startTrack(sub.track, { start: 5n, requested: 5n });
			const group = hooks.createEmpty(sub.track, 5n);
			group.writeFrame(textFrame("old", Timestamp.fromMillis(5)));
			if (skipped === "skipped") group.skip();
			else group.finish();
			if (skipped === "skipped") hooks.dropTrackGroups(sub.track, 7n, 8n, { reason: "drop" });
			sub.serve(6n);
			const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
			if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
			expect(response.start.start).toBe(6n);
			if (skipped === "skipped") {
				// The skipped group below the start is final, so it is named all the same.
				for (const run of [
					[5n, 6n],
					[7n, 8n],
				]) {
					const dropped = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
					if (!("drop" in dropped)) throw new Error("expected SUBSCRIBE_DROP");
					expect([dropped.drop.start, dropped.drop.end]).toEqual(run);
				}
			}
			expect(await sub.servedSequence()).toBe(6n);
		} finally {
			await sub.close();
		}
	});
}

// A group stale under the track's own max age is dropped below a lite-07 START: the subscriber
// asked for history, so it gave no Max Age that could have judged the group.
test("lite draft-07: a history group expired under Publisher Max Age is dropped below START", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_07, ranges: [{}], maxAge: Duration.millis(0) });
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { start: 5n, requested: 5n });
		const group = hooks.createEmpty(sub.track, 5n);
		group.writeFrame(textFrame("old", Timestamp.fromMillis(5)));
		group.finish();
		sub.serve(6n);
		hooks.answerEdge(sub.track);
		const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_07);
		if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
		expect(response.start.start).toBe(6n);
		const dropped = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_07);
		expect(given(dropped)).toEqual(["drop", 5n, 6n]);
	} finally {
		await sub.close();
	}
});

// Pre-06 an absent Group Start is the latest group. An update that drops a named floor
// re-pins there, so a group created below it afterwards is not served.
test("lite draft-05: an update dropping the floor re-pins to the latest group", async () => {
	const sub = await servedSubscription({ startGroup: 0n });
	try {
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);

		await replayUpdate({ priority: 0 }).encode(sub.client.writer, Version.DRAFT_05);
		await flush();
		sub.serve(0n);
		sub.serve(3n);
		expect(await sub.servedSequence()).toBe(3n);
	} finally {
		await sub.close();
	}
});

// A SUBSCRIBE can beat its track resolving, as one a relay serves from a copy still fetching
// upstream. Groups the track holds once it does are older than the join, so an absent Group
// Start is still the latest group known then, including one the upstream reported.
// Routed, the join reads the front's serving copy.
test.each([
	[Version.DRAFT_03, undefined, false],
	[Version.DRAFT_04, undefined, false],
	[Version.DRAFT_04, 9n, false],
	[Version.DRAFT_04, 9n, true],
	[Version.DRAFT_05, undefined, false],
	[Version.DRAFT_05, undefined, true],
])(
	"lite %s (reported %s, routed %s): a subscribe that beats its track resolving joins at its newest group",
	async (version, reported, routed) => {
		using clock = manual();
		const sub = await servedSubscription({ version, pending: true, routed });
		try {
			await sub.accept([0n, 3n, 7n], reported);
			if (reported !== undefined) {
				// The SUBSCRIBE_OK follows the floor, so these arrive after the join took it.
				expect("ok" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);
				sub.serve(8n);
				sub.serve(9n);
			}
			expect(await sub.servedHeader()).toBe(reported ?? 7n);
			expect(await sub.opensGroup(clock)).toBe(false);
		} finally {
			await sub.close();
		}
	},
);

// A track that already holds groups when the SUBSCRIBE arrives still joins at a newer largest
// its source reported, as a cold one would.
test.each([Version.DRAFT_04, Version.DRAFT_05])(
	"lite %s: a join on a track already holding groups starts at a reported newer group",
	async (version) => {
		using clock = manual();
		const sub = await servedSubscription({ version, prefill: [0n, 3n], reported: 9n });
		try {
			if (version === Version.DRAFT_04) {
				expect("ok" in (await decodeSubscribeResponse(sub.client.reader, version))).toBe(true);
			} else {
				await flush();
			}
			sub.serve(7n);
			sub.serve(9n);
			expect(await sub.servedHeader()).toBe(9n);
			expect(await sub.opensGroup(clock)).toBe(false);
		} finally {
			await sub.close();
		}
	},
);

// Lite-01/02 retain the arrival-only floor even when the answer contains history.
test.each([Version.DRAFT_01, Version.DRAFT_02])(
	"lite %s: a pending join retains its arrival-only floor",
	async (version) => {
		const sub = await servedSubscription({ version, pending: true });
		try {
			await sub.accept([0n, 3n, 7n]);
			// Newest first, the default Group Order these versions cannot change.
			expect(await sub.servedHeader()).toBe(7n);
			expect(await sub.servedHeader()).toBe(3n);
			expect(await sub.servedHeader()).toBe(0n);
		} finally {
			await sub.close();
		}
	},
);

// On an empty track the re-pin has no latest group to name, so the first group the
// track produces is served, even below the dropped floor.
test("lite draft-05: an update dropping the floor on an empty track serves the next group", async () => {
	const sub = await servedSubscription({ startGroup: 5n });
	try {
		await replayUpdate({ priority: 0 }).encode(sub.client.writer, Version.DRAFT_05);
		await flush();
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
	} finally {
		await sub.close();
	}
});

// Lite-06 encodes a floor of group 0 as 0, including a subscribe that omitted Group Start.
// That is a floor, so a later group 0 is still served.
// A held group missing its head, which no fill can bring, cannot be where the feed starts either.
// Mirrors the Rust `track::Subscriber::delivery_start`.
test("lite draft-06: START advances past a held group it cannot serve", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_06, startGroup: 5n });
	try {
		hooks.receiveTrack(sub.track);
		hooks.startTrack(sub.track, { start: 5n, requested: 5n });
		const tail = hooks.receiveGroup(sub.track, { start: 5n, offset: 1 });
		tail.writeFrame(textFrame("tail", Timestamp.fromMillis(5)));
		tail.finish();
		sub.serve(6n);
		const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
		if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
		expect(response.start.start).toBe(6n);
		expect(await sub.servedSequence()).toBe(6n);
	} finally {
		await sub.close();
	}
});

test("lite draft-06: an omitted group start still serves a group below the first one", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_06 });
	try {
		sub.serve(2n);
		expect(await sub.servedSequence()).toBe(2n);
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);
	} finally {
		await sub.close();
	}
});

// SUBSCRIBE_START pins the floor to the first served group. A later update can still
// widen it, serving the cached groups below the old floor.
test("lite draft-06: a widening update lowers the serving floor", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_06, startGroup: 10n });
	try {
		sub.serve(10n);
		expect(await sub.servedSequence()).toBe(10n);

		await replayUpdate({ priority: 0, startGroup: 5n }).encode(sub.client.writer, Version.DRAFT_06);
		await flush();

		sub.serve(5n);
		sub.serve(6n);
		// Opened together, so the newer group may take the first stream.
		const served = [await sub.servedSequence(), await sub.servedSequence()];
		expect(served.sort()).toEqual([5n, 6n]);
	} finally {
		await sub.close();
	}
});

// A lite-07 update adding a range that starts partway through a group serves that group from its
// frame, and one that adds a second range covering the next Position's group serves it whole: the
// frame starts follow the live ranges by Range ID, edit by edit.
test("lite-07 an update moves frame starts with the live ranges", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		frames: ["a", "b", "c"],
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { absolute: 0n }, end: { absolute: 1n } }],
	});
	try {
		sub.serve(0n);
		expect(await sub.servedGroup()).toMatchObject({ key: 0n, frameStart: 0, payloads: ["a", "b", "c"] });

		// Range ID 1 resumes group 1 past its first two frames.
		await replayUpdate({ priority: 0, ranges: [{ start: { absolute: 1n, frame: 2 } }] }).encode(
			sub.client.writer,
			version,
		);
		// An update that adds an unrelated range leaves that Position live.
		await replayUpdate({ priority: 0, ranges: [{ start: { absolute: 9n } }] }).encode(sub.client.writer, version);
		await flush();
		sub.serve(1n);
		expect(await sub.servedGroup()).toMatchObject({ key: 1n, frameStart: 2, payloads: ["c"] });

		// Retired, and replaced by a Position on group 2 that another range also covers: whole.
		await replayUpdate({
			priority: 0,
			remove: [1n],
			ranges: [{ start: { absolute: 2n, frame: 1 } }, { start: { time: 2n } }],
		}).encode(sub.client.writer, version);
		await flush();
		sub.serve(2n);
		expect(await sub.servedGroup()).toMatchObject({ key: 2n, frameStart: 0, payloads: ["a", "b", "c"] });
	} finally {
		await sub.close();
	}
});

test("lite-07 a Position end closes the group stream cleanly without GROUP_END", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		frames: ["a", "b", "c"],
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { absolute: 0n }, end: { absolute: 0n, frame: 2 } }],
	});
	try {
		sub.serve(0n);
		// Reaches Position(0, 2) and closes cleanly with FIN (not parked open, no GROUP_END).
		expect(await sub.servedGroup()).toMatchObject({ key: 0n, frameStart: 0, payloads: ["a", "b"], end: undefined });
	} finally {
		await sub.close();
	}

	// A group ending at the end ends its stream as usual.
	const ending = await servedSubscription({
		version,
		frames: ["a", "b"],
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { absolute: 0n }, end: { absolute: 0n, frame: 2 } }],
	});
	try {
		ending.serve(0n);
		expect(await ending.servedGroup()).toMatchObject({ key: 0n, payloads: ["a", "b"] });
	} finally {
		await ending.close();
	}

	// A Position slice [Position(0, 1), Position(0, 3)) delivers exact frames [1, 3) and closes cleanly.
	const slice = await servedSubscription({
		version,
		frames: ["a", "b", "c", "d"],
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { absolute: 0n, frame: 1 }, end: { absolute: 0n, frame: 3 } }],
	});
	try {
		slice.serve(0n);
		expect(await slice.servedGroup()).toMatchObject({
			key: 0n,
			frameStart: 1,
			payloads: ["b", "c"],
			end: undefined,
		});
	} finally {
		await slice.close();
	}
});

// The update and group are both ready when the write unblocks. Control is drained first, then
// the group is popped and positioned synchronously under the new frame cap.
test("lite draft-06: a queued frame update applies before the next group pop", async () => {
	const sub = await servedSubscription({
		version: Version.DRAFT_06,
		startGroup: 0n,
		endGroup: 1n,
		endFrame: 1,
		frames: ["a", "b", "c"],
		gated: true,
	});
	try {
		sub.serve(0n);
		await sub.parked;
		sub.serve(1n);
		await replayUpdate({ priority: 0, endGroup: 1n, endFrame: 0 }).encode(sub.client.writer, Version.DRAFT_06);
		await flush();

		sub.release();

		expect(await sub.servedGroup()).toEqual({ key: 0n, frameStart: 0, payloads: ["a", "b", "c"] });
		expect(await sub.servedGroup()).toEqual({ key: 1n, frameStart: 0, payloads: ["a"] });
	} finally {
		await sub.close();
	}
});

// The inverse ordering is equally important. Once the group is popped, its range is fixed in
// the same turn, so an update decoded while SUBSCRIBE_START is blocked only affects later groups.
test("lite draft-06: a popped group keeps its frame bounds across a queued update", async () => {
	const sub = await servedSubscription({
		version: Version.DRAFT_06,
		startGroup: 0n,
		endGroup: 0n,
		endFrame: 1,
		frames: ["a", "b", "c"],
		gated: true,
	});
	try {
		sub.serve(0n);
		await sub.parked;
		await replayUpdate({ priority: 0, endGroup: 0n, endFrame: 2 }).encode(sub.client.writer, Version.DRAFT_06);
		await flush();

		sub.release();
		expect(await sub.servedGroup()).toEqual({ key: 0n, frameStart: 0, payloads: ["a", "b"] });
	} finally {
		await sub.close();
	}
});

// Scheduling affects streams already in flight, so it cannot wait behind a response write.
// The full update remains atomic to observers.
test("lite draft-06: scheduling updates apply while SUBSCRIBE_START is blocked", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_06, startGroup: 0n, gated: true });
	try {
		sub.serve(0n);
		await sub.parked;

		await replayUpdate({ priority: 9, endGroup: 5n }).encode(sub.client.writer, Version.DRAFT_06);
		await flush();

		expect(sub.track.subscription.peek()).toEqual(
			withMax({
				priority: 9,
				// Lite-06 cannot state a minimum.
				delay: { max: Duration.millis(TEST_MAX_DELAY_MS) },
				order: "descending",
				ranges: [{ end: 5n }],
			}),
		);

		sub.release();
		expect(await sub.servedSequence()).toBe(0n);
	} finally {
		sub.release();
		await sub.close();
	}
});

// A peer FIN is the subscriber leaving, which the loop takes ahead of any ready group: it stops
// there rather than draining what is buffered, since nobody is reading the rest. Matches the Rust
// publisher's TrackEnd::PeerFin, which drops the in-flight group machines instead of draining.
test("lite draft-05: a peer FIN ends serving while the producer is still live", async () => {
	using clock = manual();
	const sub = await servedSubscription({ startGroup: 0n });
	try {
		sub.serve(0n);
		expect(await sub.servedSequence()).toBe(0n);

		// The subscriber unsubscribes. The producer doesn't know and keeps going.
		sub.client.writer.close();
		await flush();
		sub.serve(1n);

		expect(await sub.opensGroup(clock)).toBe(false);
	} finally {
		await sub.close();
	}
});

// The two halves of a bidirectional stream close independently. A peer FIN cannot unblock a
// response write by itself, so serving must race the write against decoded termination.
test("lite draft-05: a peer FIN interrupts a blocked SUBSCRIBE_START", async () => {
	const sub = await servedSubscription({ startGroup: 0n, gated: true });
	const resets = spyOn(Writer.prototype, "reset");
	try {
		sub.serve(0n);
		await sub.parked;

		sub.client.writer.close();
		await sub.serving;
		expect(resets).toHaveBeenCalledTimes(1);
	} finally {
		resets.mockRestore();
		// Also unwinds the old behavior when this regression fails.
		sub.release();
		await sub.close();
	}
});

test.each([
	["remote Cancel", Object.assign(new Error(), { source: "stream", streamErrorCode: StreamCode.Cancel }), true],
	["closed session", new StreamError(StreamCode.SessionClosed), true],
	["session Cancel", new SessionError(SessionCode.Cancel), true],
	["transport teardown", Object.assign(new Error(), { source: "session" }), true],
	["uncoded reset", Object.assign(new Error(), { source: "stream", streamErrorCode: null }), true],
	["delivery timeout", new StreamError(StreamCode.DeliveryTimeout), false],
	["session failure", new SessionError(SessionCode.Internal), false],
	["write failure", new Error("write failed"), false],
] as const)("publisher log level for %s", async (_, failure, cancelled) => {
	const sub = await servedSubscription({ startGroup: 0n, gated: true });
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const debug = spyOn(console, "debug").mockImplementation(() => {});
	try {
		sub.serve(0n);
		await sub.parked;
		sub.release(failure);
		await sub.serving;
		expect(warn).toHaveBeenCalledTimes(cancelled ? 0 : 1);
		if (cancelled) expect(debug).toHaveBeenCalledWith(expect.stringContaining("publish cancelled"));
		else expect(warn).toHaveBeenCalledWith(expect.stringContaining("publish error"));
	} finally {
		warn.mockRestore();
		debug.mockRestore();
		await sub.close();
	}
});

test("publisher logs a reset probe at debug", async () => {
	const version = Version.DRAFT_05;
	const pair = createMockTransportPair(ALPN_05, { stats: { smoothedRtt: 12 } });
	const publisher = new Publisher(pair.server, version, randomHop());
	const client = await Stream.open(pair.client, { version });
	const server = defined(await Stream.accept(pair.server, version));
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const debug = spyOn(console, "debug").mockImplementation(() => {});
	try {
		const serving = publisher.runProbe(server);
		client.writer.reset(new StreamError(StreamCode.Cancel));
		await serving;
		expect(warn).not.toHaveBeenCalled();
		expect(debug).toHaveBeenCalledWith("probe stream error", expect.any(StreamError));
	} finally {
		warn.mockRestore();
		debug.mockRestore();
		client.close();
		publisher.close();
		pair.client.close();
	}
});

// runSubscribe waits on the decoder before it returns, so a subscription that dies mid-write
// with a control still queued has to end the decoder too, or it never returns and the
// subscription leaks.
test("lite draft-05: teardown unwinds with an undelivered update queued", async () => {
	const sub = await servedSubscription({ startGroup: 0n, gated: true });
	try {
		// Group 0 parks the loop inside its SUBSCRIBE_START write.
		sub.serve(0n);
		await sub.parked;

		// The update decodes into the slot behind the parked loop, which never takes it
		// because the write it is parked on fails.
		await replayUpdate({ priority: 0, endGroup: 5n }).encode(sub.client.writer, Version.DRAFT_05);
		await flush();

		sub.release(new Error("write failed"));
		await sub.serving;
	} finally {
		await sub.close();
	}
});

// A Rust subscriber feeds this value straight into `track::Producer::finish_at`, which is
// exclusive, so an inclusive bound here silently truncates the final group across languages.
test("lite draft-05: subscribe end is the exclusive boundary", async () => {
	expect((await subscribeEnd([0, 1, 2])).group).toBe(3n);
});

// recvGroup is arrival-ordered, so the boundary has to clear the max sequence delivered,
// not the last one seen. Otherwise the boundary lands on a group already on the wire.
test("lite draft-05: subscribe end clears the max sequence when groups arrive out of order", async () => {
	expect((await subscribeEnd([0, 2, 1])).group).toBe(3n);
});

// 0 is the only encoding for "no groups at all"; an inclusive bound cannot express it
// without colliding with a track whose sole group was sequence 0.
test("lite draft-05: subscribe end is 0 when no groups were produced", async () => {
	expect((await subscribeEnd([])).group).toBe(0n);
});

// The boundary clears every produced group even when a sequence was skipped.
test("lite draft-07: subscribe end names the final boundary", async () => {
	const end = await subscribeEnd([0, 2], Version.DRAFT_07);
	expect(end.group).toBe(3n);
});

test("lite draft-07: an empty track ends at zero", async () => {
	const end = await subscribeEnd([], Version.DRAFT_07);
	expect(end.group).toBe(0n);
});

// finishAt declares the boundary while lower groups are still being produced.
test("lite draft-07: subscribe end precedes groups below a declared finish", async () => {
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_07, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const client = await Stream.open(pair.client, { version: Version.DRAFT_07 });
	const server = await Stream.accept(pair.server, Version.DRAFT_07);
	if (!server) throw new Error("publisher never accepted the subscribe stream");
	void publisher.runSubscribe(
		new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0 }),
		server,
	);

	try {
		const first = hooks.createEmpty(track, 0n);
		first.writeFrame(textFrame("hello", Timestamp.fromMillis(0)));
		first.finish();
		track.finishAt({ group: 2n, frame: 0 });

		const start = await decodeSubscribeResponse(client.reader, Version.DRAFT_07);
		expect("start" in start).toBe(true);
		const pending = decodeSubscribeResponse(client.reader, Version.DRAFT_07);
		const early = await pending;
		expect("end" in early).toBe(true);

		const second = hooks.createEmpty(track, 1n);
		second.writeFrame(textFrame("hello", Timestamp.fromMillis(1)));
		second.finish();
		track.finish();
		track.close();

		const resp = await pending;
		if (!("end" in resp)) throw new Error("expected SUBSCRIBE_END");
		expect(resp.end.group).toBe(2n);
	} finally {
		publisher.close();
		client.close();
	}
});

// Serves one group with its stream open held until `open(ok)`, and returns the pending
// SUBSCRIBE_END plus the call that lets the open succeed or fail.
async function heldOpenEnd() {
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_07, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	let open!: (ok: boolean) => void;
	const opened = new Promise<boolean>((resolve) => {
		open = resolve;
	});
	const tryOpen = Writer.tryOpen;
	const opens = spyOn(Writer, "tryOpen").mockImplementation(async (quic, options) => {
		if (!(await opened)) throw new Error("session closed");
		return tryOpen(quic, options);
	});

	const client = await Stream.open(pair.client, { version: Version.DRAFT_07 });
	const server = await Stream.accept(pair.server, Version.DRAFT_07);
	if (!server) throw new Error("publisher never accepted the subscribe stream");
	void publisher.runSubscribe(
		new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0 }),
		server,
	);

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame(textFrame("hello"));
	group.finish();
	track.finish();
	track.close();

	const start = await decodeSubscribeResponse(client.reader, Version.DRAFT_07);
	expect("start" in start).toBe(true);
	const end = decodeSubscribeResponse(client.reader, Version.DRAFT_07);

	return {
		end,
		open,
		next: () => decodeSubscribeResponse(client.reader, Version.DRAFT_07),
		close() {
			opens.mockRestore();
			publisher.close();
			client.close();
		},
	};
}

// The end is known even when a group is waiting for stream credit.
test("lite draft-07: subscribe end precedes a blocked stream open", async () => {
	const held = await heldOpenEnd();
	try {
		const early = await held.end;
		expect("end" in early).toBe(true);

		held.open(true);
		const resp = await held.end;
		if (!("end" in resp)) throw new Error("expected SUBSCRIBE_END");
		expect(resp.end.group).toBe(1n);
	} finally {
		held.close();
	}
});

// A failed open does not prevent the declared boundary from reaching the subscriber.
test("lite draft-07: subscribe end precedes a failed stream open", async () => {
	const held = await heldOpenEnd();
	try {
		held.open(false);
		const resp = await held.end;
		if (!("end" in resp)) throw new Error("expected SUBSCRIBE_END");
		expect(resp.end.group).toBe(1n);
		const dropped = await held.next();
		if (!("drop" in dropped)) throw new Error("expected SUBSCRIBE_DROP");
		expect([dropped.drop.start, dropped.drop.end]).toEqual([0n, 1n]);
	} finally {
		held.close();
	}
});

// A stream that fails after its FIN may have lost its header, so the group is still dropped.
test("lite draft-07: a group whose close fails is dropped", async () => {
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_07, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const createUni = pair.server.createUnidirectionalStream.bind(pair.server);
	spyOn(pair.server, "createUnidirectionalStream").mockImplementation(async (options) => {
		const writer = (await createUni(options)).getWriter();
		return new WritableStream<Uint8Array>({
			write: (chunk) => writer.write(chunk),
			close: () => {
				writer.abort(new Error("connection lost")).catch(() => void 0);
				throw new Error("connection lost");
			},
		});
	});

	const client = await Stream.open(pair.client, { version: Version.DRAFT_07 });
	const server = await Stream.accept(pair.server, Version.DRAFT_07);
	if (!server) throw new Error("publisher never accepted the subscribe stream");
	void publisher.runSubscribe(
		new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0 }),
		server,
	);

	try {
		track.appendGroup(textFrame("hello", Timestamp.fromMillis(0))).finish();
		track.finish();
		track.close();

		const start = await decodeSubscribeResponse(client.reader, Version.DRAFT_07);
		expect("start" in start).toBe(true);
		const end = await decodeSubscribeResponse(client.reader, Version.DRAFT_07);
		if (!("end" in end)) throw new Error("expected SUBSCRIBE_END");
		const dropped = await decodeSubscribeResponse(client.reader, Version.DRAFT_07);
		if (!("drop" in dropped)) throw new Error("expected SUBSCRIBE_DROP");
		expect([dropped.drop.start, dropped.drop.end]).toEqual([0n, 1n]);
	} finally {
		publisher.close();
		client.close();
	}
});

test("blocked DROP responses stop opening later groups", async () => {
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_07, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const client = await Stream.open(pair.client, { version: Version.DRAFT_07 });
	const server = await Stream.accept(pair.server, Version.DRAFT_07);
	if (!server) throw new Error("missing subscribe stream");
	const opens = spyOn(Writer, "tryOpen").mockImplementation(async () => {
		// Every open in flight fails together, as when the session closes.
		await yieldNow();
		throw new Error("session closed");
	});
	let release!: () => void;
	const gate = new Promise<void>((resolve) => {
		release = resolve;
	});
	let blocked!: () => void;
	const waiting = new Promise<void>((resolve) => {
		blocked = resolve;
	});
	const write = server.writer.write.bind(server.writer);
	let held = false;
	const writes = spyOn(server.writer, "write").mockImplementation(async (chunk) => {
		if (!held && chunk.length === 1 && chunk[0] === 2) {
			held = true;
			blocked();
			await gate;
		}
		await write(chunk);
	});
	const append = (key: number) => {
		const group = hooks.createEmpty(track, BigInt(key));
		group.writeFrame(textFrame("frame", Timestamp.fromMillis(key)));
		group.finish();
	};
	for (let key = 0; key < 8; key++) append(key);
	const serving = publisher.runSubscribe(
		replaySubscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0 }),
		server,
	);
	try {
		expect("start" in (await decodeSubscribeResponse(client.reader, Version.DRAFT_07))).toBe(true);
		await waiting;
		expect(opens).toHaveBeenCalledTimes(8);
		for (let key = 8; key < 72; key++) append(key);
		// One executor turn drains pending signal notifications without advancing time.
		await new Promise<void>((resolve) => setImmediate(resolve));
		expect(opens).toHaveBeenCalledTimes(8);
		release();
		track.finish();
		track.close();
		let dropped = 0;
		// Lite-07 keeps the stream open past SUBSCRIBE_END, so read until every group is named.
		while (dropped < 72) {
			const response = await decodeSubscribeResponseMaybe(client.reader, Version.DRAFT_07);
			if (!response) break;
			if ("drop" in response) dropped += Number(response.drop.end - response.drop.start);
		}
		expect(dropped).toBe(72);
		expect(opens).toHaveBeenCalledTimes(72);
		client.writer.close();
		await serving;
	} finally {
		release();
		writes.mockRestore();
		opens.mockRestore();
		publisher.close();
		client.close();
		broadcast.close();
	}
});

/** One group stream the publisher put on the wire. */
type Served = {
	key: bigint;
	frameStart: number;
	payloads: string[];
	// A metadata subscription's plain frame sizes, in place of its payloads.
	sizes?: number[];
	times?: bigint[];
	end?: bigint;
	endDelta?: bigint;
};

/** Drain one group stream, returning its header, frames and end; `meta` reads sizes in place of payloads. */
async function readServed(stream: ReadableStream<Uint8Array>, version: Version, meta = false): Promise<Served> {
	const reader = new Reader(stream, undefined, version);
	await reader.u53(); // stream type
	const header = await GroupMessage.decode(reader, version);

	const payloads: string[] = [];
	// A metadata subscription's frames carry their plain sizes, and no payload.
	const sizes: number[] = [];
	const times: bigint[] = [];
	let end: bigint | undefined;
	let endDelta: bigint | undefined;
	// Lite-07 omits frame 0's delta, counts a later stream's first from the group's start, and
	// GROUP_END from the last frame.
	const lengthFirst = hasLengthFirst(version);
	let ts = lengthFirst ? header.key : 0n;
	let implicit = lengthFirst && header.frameStart === 0;
	while (!(await reader.done())) {
		// Each frame is a zigzag timestamp delta, then a length-prefixed payload. Lite-07
		// leads with the size plus one instead, where 0 is GROUP_END and its End delta, and
		// carries the timestamp deltas unsigned.
		const length = lengthFirst ? (await reader.u53()) - 1 : undefined;
		if (length === -1) {
			endDelta = await reader.u62();
			end = ts + endDelta;
			continue;
		}
		const raw = implicit ? 0n : await reader.u62();
		ts += lengthFirst ? raw : (raw >> 1n) ^ -(raw & 1n);
		implicit = false;
		times.push(ts);
		const size = length ?? (await reader.u53());
		if (meta) sizes.push(size);
		else payloads.push(new TextDecoder().decode(await reader.read(size)));
	}
	const served = { key: header.key, frameStart: header.frameStart, payloads };
	if (meta) return { ...served, sizes, times, end, endDelta };
	return lengthFirst ? { ...served, times, end, endDelta } : served;
}

/**
 * Serves `groups` (frame payloads per group, keyed by sequence) under `bounds`, and
 * reports every group stream that reached the wire plus the resolved
 * SUBSCRIBE_START / SUBSCRIBE_END range. A group in `received` arrived as a tail
 * starting at that frame.
 */
async function serve(
	groups: Record<number, string[]>,
	bounds: { startGroup?: bigint; startFrame?: number; endGroup?: bigint; endFrame?: number },
	received: Record<number, number> = {},
): Promise<{ start?: bigint; end?: bigint; served: Served[] }> {
	using clock = manual();
	const pair = createMockTransportPair(ALPN_06);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_06, randomHop(), origin.consume());

	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const client = await Stream.open(pair.client, { version: Version.DRAFT_06 });
	const server = await Stream.accept(pair.server, Version.DRAFT_06);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	const msg = new Subscribe({
		id: 0n,
		broadcast: Path.from("test"),
		track: "video",
		priority: 0,
		startGroup: bounds.startGroup,
		startFrame: bounds.startFrame ?? 0,
		endGroup: bounds.endGroup,
		endFrame: bounds.endFrame,
	});
	void publisher.runSubscribe(msg, server);

	for (const [key, frames] of Object.entries(groups)) {
		const start = received[Number(key)];
		const group =
			start === undefined
				? hooks.createEmpty(track, BigInt(key))
				: hooks.receiveGroup(track, { start: BigInt(key), offset: start });
		for (const frame of frames) group.writeFrame(textFrame(frame, Timestamp.fromMillis(Number(key))));
		group.finish();

		// Let the publisher drain each group before the next, so the streams arrive in
		// the order written rather than whatever the cache hands over in one batch.
		await clock.advance(Duration.ZERO);
	}
	track.finish();
	track.close();

	const reader = pair.client.incomingUnidirectionalStreams.getReader();
	try {
		const served: Served[] = [];
		for (;;) {
			// The publisher may simply have nothing more to send, so give the read an idle
			// window. Cancel rather than release below: releasing with a read still pending
			// would throw.
			const read = reader.read();
			if (!(await settlesWithin(read, clock, Duration.millis(50)))) break;
			const next = await read;
			if (next.done) break;

			served.push(await readServed(next.value, Version.DRAFT_06));
		}

		let start: bigint | undefined;
		let end: bigint | undefined;
		for (;;) {
			const resp = await decodeSubscribeResponse(client.reader, Version.DRAFT_06);
			if ("start" in resp) start = resp.start.start;
			if ("end" in resp) {
				end = resp.end.group;
				break;
			}
		}
		return { start, end, served };
	} finally {
		// Settles the pending read as well as dropping the stream.
		await reader.cancel();
		broadcast.close();
		client.close();
	}
}

// The response has no per-frame index, so the receiver numbers what it gets from the
// GROUP header. Ignoring the requested start would relabel frame 0 as frame N.
test("lite draft-06: a subscription starting mid-group skips the head", async () => {
	const { served } = await serve({ 0: ["a", "b", "c", "d"] }, { startGroup: 0n, startFrame: 2 });
	expect(served).toEqual([{ key: 0n, frameStart: 2, payloads: ["c", "d"] }]);
});

// A start at the group's final frame count is a valid, empty range: FIN, don't reset.
// A relay resuming a parked track asks for exactly this.
test("lite draft-06: a subscription starting at the end of a group serves it empty", async () => {
	const { start, served } = await serve({ 0: ["a", "b"] }, { startGroup: 0n, startFrame: 2 });
	expect(start).toBe(0n);
	expect(served).toEqual([{ key: 0n, frameStart: 2, payloads: [] }]);
});

// A received tail that ends where it starts is the same valid, empty range.
test("lite draft-06: an empty received tail is served empty at its start", async () => {
	const { served } = await serve({ 0: [] }, { startGroup: 0n, startFrame: 5 }, { 0: 5 });
	expect(served).toEqual([{ key: 0n, frameStart: 5, payloads: [] }]);
});

// The end bound is inclusive.
test("lite draft-06: a subscription capped mid-group stops at the end frame", async () => {
	const { served } = await serve(
		{ 0: ["a", "b", "c", "d"] },
		{ startGroup: 0n, startFrame: 1, endGroup: 0n, endFrame: 2 },
	);
	expect(served).toEqual([{ key: 0n, frameStart: 1, payloads: ["b", "c"] }]);
});

// The default is the whole group, byte-identical to a draft with no such field.
test("lite draft-06: an unbounded subscription serves the whole group", async () => {
	const { served } = await serve({ 0: ["a", "b"] }, {});
	expect(served).toEqual([{ key: 0n, frameStart: 0, payloads: ["a", "b"] }]);
});

// The frame bounds qualify their own group and nothing else. Without a span like this,
// an implementation that caps every group passes just as well.
test("lite draft-06: frame bounds apply only to the groups they name", async () => {
	const { served } = await serve(
		{ 0: ["a0", "a1", "a2"], 1: ["b0", "b1", "b2"], 2: ["c0", "c1", "c2"] },
		{ startGroup: 0n, startFrame: 2, endGroup: 2n, endFrame: 0 },
	);
	expect(served).toEqual([
		{ key: 0n, frameStart: 2, payloads: ["a2"] },
		// Between the bounds: served whole, from frame 0, with no cap.
		{ key: 1n, frameStart: 0, payloads: ["b0", "b1", "b2"] },
		{ key: 2n, frameStart: 0, payloads: ["c0"] },
	]);
});

// A group below the requested start was never asked for. Serving it also lets
// SUBSCRIBE_START name a group below the start, which the draft forbids.
test("lite draft-06: groups below the start group are not served", async () => {
	const { start, served } = await serve({ 0: ["x"], 1: ["y"], 2: ["z"] }, { startGroup: 1n });
	expect(served.map((s) => s.key)).toEqual([1n, 2n]);
	expect(start).toBe(1n);
});

// The end group is inclusive; anything past it is outside the subscription.
test("lite draft-06: groups past the end group are not served", async () => {
	const { served } = await serve({ 0: ["w"], 1: ["x"], 2: ["y"], 3: ["z"] }, { startGroup: 1n, endGroup: 2n });
	expect(served.map((s) => s.key)).toEqual([1n, 2n]);
});

// SUBSCRIBE_END names the track's exclusive final boundary, not the capped delivered
// range: a Rust peer feeds it into finish_at, so a truncated value would silently drop
// the held-back groups across languages.
test("lite draft-06: a capped subscription still reports the track's final boundary", async () => {
	const { end } = await serve({ 0: ["w"], 1: ["x"], 2: ["y"], 3: ["z"] }, { startGroup: 1n, endGroup: 2n });
	expect(end).toBe(4n);
});

// A session at its concurrent stream cap parks a group's open until the peer frees a slot.
// That can outlast the subscription, and the queued group holds its frames the whole time.
// Serves one finished group to a subscriber over a transport that has no stream slot free,
// so the group sits queued inside the open until `freeSlot` is called. `outcome` settles
// with what became of the group once the slot frees, so no test has to guess at a delay.
async function saturatedGroup() {
	const pair = createMockTransportPair(ALPN_05);

	let freeSlot!: () => void;
	const slot = new Promise<void>((resolve) => {
		freeSlot = resolve;
	});

	let opening!: () => void;
	const opened = new Promise<void>((resolve) => {
		opening = resolve;
	});

	let reset!: () => void;
	let wrote!: () => void;
	const outcome = Promise.race([
		new Promise<"reset">((resolve) => {
			reset = () => resolve("reset");
		}),
		new Promise<"sent">((resolve) => {
			wrote = () => resolve("sent");
		}),
	]);

	const groupStream = new WritableStream<Uint8Array>({ write: () => wrote(), abort: () => reset() });

	// Stand in for a transport at its stream cap, which parks the open the way Firefox does
	// rather than rejecting it, whatever we asked for.
	const requested: unknown[] = [];
	pair.server.createUnidirectionalStream = async (options?: unknown) => {
		requested.push(createOptions(options));
		opening();
		await slot;
		return groupStream;
	};

	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_05, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const client = await Stream.open(pair.client, { version: Version.DRAFT_05 });
	const server = await Stream.accept(pair.server, Version.DRAFT_05);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	const msg = new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0 });
	void publisher.runSubscribe(msg, server);

	// A finished group still has frames to send, so its own close must not drop it.
	const group = hooks.createEmpty(track, 0n);
	group.writeFrame(textFrame("hello"));
	group.finish();

	// The group is queued inside the open from here on.
	await opened;

	return {
		client,
		track,
		freeSlot,
		outcome,
		requested,
		close: () => {
			publisher.close();
			broadcast.close();
		},
	};
}

// Group streams wait for the peer's stream limit like any open: the line, not the transport,
// decides which waiting open a returning slot goes to.
test("lite draft-05: group streams wait for a slot", async () => {
	const { requested, freeSlot, close } = await saturatedGroup();

	expect(requested).toEqual([{ sendOrder: expect.any(Number), waitUntilAvailable: false }]);

	freeSlot();
	close();
});

// The header is part of the group's lifetime too. If it blocks on flow control, advancing
// the live edge must reset the stream without waiting for that write to finish.
test("lite draft-05: a blocked group header is reset when the group expires", async () => {
	const pair = createMockTransportPair(ALPN_05);

	let started!: () => void;
	const headerStarted = new Promise<void>((resolve) => {
		started = resolve;
	});
	let release!: () => void;
	const blocked = new Promise<void>((resolve) => {
		release = resolve;
	});
	let reset!: () => void;
	const streamReset = new Promise<void>((resolve) => {
		reset = resolve;
	});
	const closed = new Promise<void>(() => {});
	const writable = {
		getWriter: () => ({
			closed,
			write: async () => {
				started();
				await blocked;
			},
			close: async () => {},
			abort: async () => {
				reset();
			},
		}),
		abort: async () => {},
	} as unknown as WritableStream<Uint8Array>;
	pair.server.createUnidirectionalStream = async () => writable;

	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_05, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const client = await Stream.open(pair.client, { version: Version.DRAFT_05 });
	const server = await Stream.accept(pair.server, Version.DRAFT_05);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	try {
		void publisher.runSubscribe(
			new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0 }),
			server,
		);

		const old = hooks.createEmpty(track, 0n);
		old.writeFrame({ payload: new TextEncoder().encode("old"), timestamp: Timestamp.fromMillis(0) });
		old.finish();
		await headerStarted;

		const edge = hooks.createEmpty(track, 1n);
		edge.writeFrame({ payload: new TextEncoder().encode("edge"), timestamp: Timestamp.fromMillis(1000) });
		edge.finish();

		await streamReset;
	} finally {
		release();
		publisher.close();
		client.close();
		broadcast.close();
	}
});

test("lite draft-05: a group waiting for a stream slot is dropped when the subscriber leaves", async () => {
	using clock = manual();
	const { client, track, freeSlot, outcome, close } = await saturatedGroup();

	client.close();

	// Seeing the close is what cancels the queued open, so wait for the publisher to drop
	// the subscription rather than racing it against the slot below.
	while (track.subscription.peek() !== undefined) await track.subscription.changed();

	// The slot is kept for the next open, never used to send the dropped group.
	freeSlot();
	expect(await settlesWithin(outcome, clock, Duration.millis(20))).toBe(false);

	close();
});

// The publisher FINs the subscribe stream itself once a track ends, which must not be
// mistaken for the subscriber leaving: SUBSCRIBE_END counts those queued groups as
// delivered, so dropping them here would strand the tail of every finite track. The FIN
// tells the subscriber every group is accounted for, so it waits for the queued group.
test("lite draft-05: a group waiting for a stream slot survives the track finishing", async () => {
	using clock = manual();
	const { client, track, freeSlot, outcome, close } = await saturatedGroup();

	track.finish();
	track.close();

	// SUBSCRIBE_END goes out while the group is still waiting for its slot.
	for (;;) {
		const resp = await decodeSubscribeResponse(client.reader, Version.DRAFT_05);
		if ("end" in resp) break;
	}

	// The FIN holds until the queued group is on the wire.
	const fin = client.reader.closed.then(() => "fin" as const);
	expect(await settlesWithin(fin, clock, Duration.millis(20))).toBe(false);

	freeSlot();
	expect(await outcome).toBe("sent");
	expect(await fin).toBe("fin");

	close();
});

// `smoothedRtt` is a DOMHighResTimeStamp, so a real browser hands back a fractional
// millisecond. The varint encoder converts with `BigInt`, which throws on a fraction,
// and `runProbe`'s catch would then close the probe stream for the rest of the
// session. Drive the real loop so removing the rounding fails this test.
// `estimatedSendRate` is a double as well, so it may be fractional, NaN, or infinite.
const PROBE_RATES: [string, number, number | undefined][] = [
	["a whole", 1_000_000, 1_000_000],
	["a fractional", 1_000_000.6, 1_000_001],
	["a zero", 0, 1],
	["a NaN", Number.NaN, undefined],
	["an infinite", Number.POSITIVE_INFINITY, undefined],
	["a negative", -5, undefined],
];
test.each(PROBE_RATES)("runProbe rounds a fractional smoothedRtt and sanitizes %s send rate", async (_, rate, want) => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN_05, {
		stats: { estimatedSendRate: rate, smoothedRtt: 12.34 },
	});
	const publisher = new Publisher(pair.server, Version.DRAFT_05, randomHop());

	// The subscriber opens the probe stream; the publisher only replies on it.
	const client = await Stream.open(pair.client, { version: Version.DRAFT_05 });
	const server = await Stream.accept(pair.server, Version.DRAFT_05);
	if (!server) throw new Error("publisher never accepted the probe stream");

	// `runProbe` loops until the stream closes, so close it rather than leaving the
	// task running past the end of the test.
	const probing = publisher.runProbe(server);
	try {
		// The first report waits out the probe interval.
		const probe = await clock.drive(ProbeMessage.decodeMaybe(client.reader, Version.DRAFT_05));
		expect(probe).toBeDefined();
		expect(probe?.rtt).toBe(12);
		expect(probe?.bitrate).toBe(want);
	} finally {
		client.close();
		await probing;
	}
});

// A join over a long history of gaps, as a lite-06 track keyed by timestamp carries one per group,
// names only the gaps from the group below its start up, and an update keeping its start names none
// of the rest: they lie past a group its budget skipped, which the subscriber is not owed. A wider
// budget names the gaps between the groups it newly serves, and of the history below them only the
// drop reaching up to the lowest, never a drop per gap. One lowering its start asks for whatever is
// left, so it is named then, on a front too, whose copies reported it once already. Mirrors the Rust
// `a_join_names_no_gap_past_a_skipped_group` and `a_widened_budget_names_the_history_once`.
for (const routed of [false, true, "nested"] as const) {
	for (const widen of [false, true]) {
		const on = `${routed === "nested" ? " on a front of a front" : routed ? " on a front" : ""}${widen ? " widened" : ""}`;
		test(`lite draft-06: a join names no gap past a skipped group${on}`, async () => {
			// Frozen, so no group goes stale by its arrival while the test runs.
			const keys = Array.from({ length: 50 }, (_, i) => BigInt(i * 20));
			const sub = await servedSubscription({
				version: Version.DRAFT_06,
				prefill: keys,
				dropped: keys.map((key) => [key + 1n, key + 20n]),
				maxDelay: 100,
				routed,
			});
			try {
				const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
				if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
				const start = response.start.start;
				if (start === undefined) throw new Error("expected a start");
				expect(start).toBeGreaterThan(0n);
				const drop = async () => {
					const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
					if (!("drop" in response)) throw new Error("expected SUBSCRIBE_DROP");
					return [response.drop.start, response.drop.end];
				};
				// The gap below the start, then each above it.
				for (let key = start - 20n; key < 1000n; key += 20n)
					expect(await drop()).toEqual([key + 1n, key + 20n]);

				// An update keeping the start names none of the older gaps either: the next drop is a new one.
				await new SubscribeUpdate({ priority: 1, maxDelay: 100 }).encode(sub.client.writer, Version.DRAFT_06);
				while (topPolicy(sub.track.subscription.peek())?.priority !== 1) await sub.track.subscription.changed();
				hooks.dropTrackGroups(sub.track, 1001n, 1020n, { reason: "drop" });
				expect(await drop()).toEqual([1001n, 1020n]);

				// A wider budget serves the cached groups it newly covers below the start, and names the
				// gaps between them and the drop below the lowest: the next drop after those is a new one.
				const maxDelay = widen ? 200 : 100;
				const named = new Set<string>();
				if (widen) {
					await new SubscribeUpdate({ priority: 2, maxDelay }).encode(sub.client.writer, Version.DRAFT_06);
					const covered = new Set<string>();
					for (let key = start - 120n; key < start - 20n; key += 20n)
						covered.add(String([key + 1n, key + 20n]));
					while (named.size < covered.size) {
						const next = String(await drop());
						expect(covered).toContain(next);
						named.add(next);
					}
					hooks.dropTrackGroups(sub.track, 1021n, 1040n, { reason: "drop" });
					expect(await drop()).toEqual([1021n, 1040n]);
				}

				// One lowering the start asks for the rest, so each gap there not named yet is named then.
				await new SubscribeUpdate({ priority: 3, maxDelay, startGroup: 1n }).encode(
					sub.client.writer,
					Version.DRAFT_06,
				);
				const rest: string[] = [];
				for (let key = 0n; key < start - 20n; key += 20n) rest.push(String([key + 1n, key + 20n]));
				while (!rest.every((gap) => named.has(gap))) {
					const gap = String(await drop());
					expect(named).not.toContain(gap);
					named.add(gap);
				}
				// Nothing more: the next drop is a new one.
				while (topPolicy(sub.track.subscription.peek())?.priority !== 3) await sub.track.subscription.changed();
				hooks.dropTrackGroups(sub.track, 1041n, 1060n, { reason: "drop" });
				expect(await drop()).toEqual([1041n, 1060n]);
			} finally {
				await sub.close();
			}
		});
	}
}

test("lite draft-06: a narrowed budget leaves cached history for a later widening", async () => {
	const version = Version.DRAFT_06;
	using _clock = manual();
	const sub = await servedSubscription({ version, prefill: [0n, 1000n, 2000n, 3000n], maxDelay: 1500 });
	try {
		const response = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
		expect(response.start.start).toBe(1000n);
		expect([await sub.servedHeader(), await sub.servedHeader(), await sub.servedHeader()].sort()).toEqual([
			1000n,
			2000n,
			3000n,
		]);

		// A fresh drop marks the end of the update. Nothing declared group zero lost before it.
		await new SubscribeUpdate({ priority: 1, maxDelay: 500 }).encode(sub.client.writer, version);
		while (topPolicy(sub.track.subscription.peek())?.priority !== 1) await sub.track.subscription.changed();
		hooks.dropTrackGroups(sub.track, 3001n, 3002n, { reason: "drop" });
		const next = await decodeSubscribeResponse(sub.client.reader, version);
		if (!("drop" in next)) throw new Error("expected SUBSCRIBE_DROP");
		expect([next.drop.start, next.drop.end]).toEqual([3001n, 3002n]);

		await new SubscribeUpdate({ priority: 2, maxDelay: 3500 }).encode(sub.client.writer, version);
		expect(await sub.servedHeader()).toBe(0n);
	} finally {
		await sub.close();
	}
});

// A drop learned after the start resolved, reaching up to it, is named as the join names that run:
// the start's group has nothing before it there. One further below is not. Mirrors the Rust
// `a_drop_reaching_the_start_after_it_resolved_is_named`.
for (const stale of [false, true]) {
	test(`lite draft-06: a drop reaching the start after it resolved is named${stale ? " unless stale" : ""}`, async () => {
		// Frozen, so no group goes stale by its arrival while the test runs.
		const keys = Array.from({ length: 50 }, (_, i) => BigInt(i * 20));
		const sub = await servedSubscription({
			version: Version.DRAFT_06,
			prefill: keys,
			dropped: keys.filter((key) => key !== 820n && key !== 860n).map((key) => [key + 1n, key + 20n]),
			maxDelay: 100,
		});
		try {
			const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
			if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
			expect(response.start.start).toBe(880n);
			const drop = async () => {
				const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
				if (!("drop" in response)) throw new Error("expected SUBSCRIBE_DROP");
				return [response.drop.start, response.drop.end];
			};
			for (let key = 880n; key < 1000n; key += 20n) expect(await drop()).toEqual([key + 1n, key + 20n]);
			hooks.dropTrackGroups(sub.track, 821n, 840n, { reason: "drop" });
			hooks.dropTrackGroups(sub.track, 861n, 880n, stale ? staleHole(100) : { reason: "drop" });
			hooks.dropTrackGroups(sub.track, 1001n, 1020n, { reason: "drop" });
			if (!stale) expect(await drop()).toEqual([861n, 880n]);
			expect(await drop()).toEqual([1001n, 1020n]);
		} finally {
			await sub.close();
		}
	});
}

// A start lowered by an update that also ends the subscription owes only the drops up to that end,
// not every one held below where delivery started. Mirrors the Rust
// `a_lowered_start_names_only_the_drops_within_its_end`.
for (const routed of [false, true] as const) {
	test(`lite draft-06: a lowered start names only the drops within its end${routed ? " on a front" : ""}`, async () => {
		// Frozen, so no group goes stale by its arrival while the test runs.
		const keys = Array.from({ length: 50 }, (_, i) => BigInt(i * 20));
		const sub = await servedSubscription({
			version: Version.DRAFT_06,
			prefill: keys,
			// The gap above group 80 lands later, so the drops owed before it are known in full.
			dropped: keys.filter((key) => key !== 80n).map((key) => [key + 1n, key + 20n]),
			maxDelay: 100,
			routed,
		});
		try {
			const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
			if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
			const start = response.start.start;
			if (start === undefined) throw new Error("expected a start");
			for (let key = start - 20n; key < 1000n; key += 20n) {
				const next = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
				if (!("drop" in next)) throw new Error("expected SUBSCRIBE_DROP");
			}
			await new SubscribeUpdate({ priority: 1, maxDelay: 100, startGroup: 1n, endGroup: 100n }).encode(
				sub.client.writer,
				Version.DRAFT_06,
			);
			while (topPolicy(sub.track.subscription.peek())?.priority !== 1) await sub.track.subscription.changed();
			hooks.dropTrackGroups(sub.track, 81n, 100n, { reason: "drop" });
			const named: bigint[][] = [];
			for (;;) {
				const next = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
				if (!("drop" in next)) throw new Error("expected SUBSCRIBE_DROP");
				named.push([next.drop.start, next.drop.end]);
				if (next.drop.start === 81n) break;
			}
			// The gaps within the end, and then the one landing later: none past the end.
			expect(named).toEqual([
				[1n, 20n],
				[21n, 40n],
				[41n, 60n],
				[61n, 80n],
				[81n, 100n],
			]);
		} finally {
			await sub.close();
		}
	});
}

// A stale verdict a relay's copy received below where delivery starts, which settles the reader, is
// named once a group a wider budget re-offers lowers the start past it: the reader's scan takes it in
// again, as nothing else would while the track stays live. Mirrors the Rust
// `a_lowered_start_names_a_stale_verdict_it_passes`.
test("lite draft-06: a lowered start names a stale verdict it passes", async () => {
	// Frozen, so no group goes stale by its arrival while the test runs.
	const keys = Array.from({ length: 50 }, (_, i) => BigInt(i * 20));
	const sub = await servedSubscription({
		version: Version.DRAFT_06,
		prefill: keys,
		dropped: keys.map((key) => [key + 1n, key + 20n]),
		maxDelay: 100,
		received: { start: 0n },
	});
	try {
		const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
		if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
		const start = response.start.start;
		if (start === undefined) throw new Error("expected a start");
		const drop = async () => {
			const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
			if (!("drop" in response)) throw new Error("expected SUBSCRIBE_DROP");
			return String([response.drop.start, response.drop.end]);
		};
		for (let key = start - 20n; key < 1000n; key += 20n) await drop();
		const key = start - 70n;
		hooks.dropTrackGroups(sub.track, key, key + 1n, staleHole(200));
		await new SubscribeUpdate({ priority: 1, maxDelay: 200 }).encode(sub.client.writer, Version.DRAFT_06);
		const stale = String([key, key + 1n]);
		const named: string[] = [];
		while (!named.includes(stale)) named.push(await drop());
		expect(named).toContain(stale);
	} finally {
		await sub.close();
	}
});

// A start lowered by an update that also raises the end judges the drops it owes within the new end:
// a stale verdict judged within the old one no longer settles the reader, so it stays untold rather
// than settling a key the new end leaves fetchable. Mirrors the Rust
// `a_lowered_start_judges_its_drops_within_the_raised_end`.
test("lite draft-06: a lowered start judges its drops within the raised end", async () => {
	// Frozen, so no group goes stale by its arrival while the test runs.
	const keys = Array.from({ length: 50 }, (_, i) => BigInt(i * 20));
	const sub = await servedSubscription({
		version: Version.DRAFT_06,
		prefill: keys,
		dropped: keys.map((key) => [key + 1n, key + 20n]),
		maxDelay: 100,
		received: { start: 0n },
	});
	try {
		const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
		if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
		const start = response.start.start;
		if (start === undefined) throw new Error("expected a start");
		const drop = async () => {
			const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
			if (!("drop" in response)) throw new Error("expected SUBSCRIBE_DROP");
			return String([response.drop.start, response.drop.end]);
		};
		for (let key = start - 20n; key < 1000n; key += 20n) await drop();
		const old = start + 40n;
		await new SubscribeUpdate({ priority: 1, maxDelay: 100, endGroup: old }).encode(
			sub.client.writer,
			Version.DRAFT_06,
		);
		while (topPolicy(sub.track.subscription.peek())?.priority !== 1) await sub.track.subscription.changed();
		const key = start - 70n;
		hooks.dropTrackGroups(sub.track, key, key + 1n, staleHole(200, old + 1n));
		await new SubscribeUpdate({ priority: 2, maxDelay: 100, startGroup: 1n, endGroup: start + 80n }).encode(
			sub.client.writer,
			Version.DRAFT_06,
		);
		// The drops a lowered start owes go out in order, up to the gap below where delivery started.
		const last = String([start - 39n, start - 20n]);
		const named: string[] = [];
		while (!named.includes(last)) named.push(await drop());
		expect(named).toContain(String([21n, 40n]));
		expect(named).not.toContain(String([key, key + 1n]));
	} finally {
		await sub.close();
	}
});

// A relay's copy whose own feed starts above history it holds from an earlier feed vouches for none
// of that history, so a wider budget names none of it: the scan holds it below where delivery starts.
// Mirrors the Rust
// `a_widened_budget_names_no_history_below_a_copys_feed`.
// A copy whose upstream subscription a widening restated still vouches only from the START it got:
// its upstream re-offers what lies below, which may still be on its way.
for (const restated of [false, true]) {
	test(`lite draft-06: a widened budget names no history below a copy's feed${restated ? " restated" : ""}`, async () => {
		// Frozen, so no group goes stale by its arrival while the test runs.
		const keys = Array.from({ length: 50 }, (_, i) => BigInt(i * 20));
		const sub = await servedSubscription({
			version: Version.DRAFT_06,
			prefill: keys,
			dropped: keys.map((key) => [key + 1n, key + 20n]),
			maxDelay: 100,
			routed: true,
			received: { start: 500n },
		});
		try {
			const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
			if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
			const start = response.start.start;
			if (start === undefined) throw new Error("expected a start");
			expect(start).toBeGreaterThan(600n);
			const drop = async () => {
				const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
				if (!("drop" in response)) throw new Error("expected SUBSCRIBE_DROP");
				return [response.drop.start, response.drop.end];
			};
			for (let key = start - 20n; key < 1000n; key += 20n) expect(await drop()).toEqual([key + 1n, key + 20n]);

			if (restated) hooks.restateTrack(sub.track);
			await new SubscribeUpdate({ priority: 1, maxDelay: 200 }).encode(sub.client.writer, Version.DRAFT_06);
			while (topPolicy(sub.track.subscription.peek())?.priority !== 1) await sub.track.subscription.changed();
			const covered = new Set<string>();
			for (let key = start - 120n; key < start - 20n; key += 20n) covered.add(String([key + 1n, key + 20n]));
			const named = new Set<string>();
			while (named.size < covered.size) {
				const next = String(await drop());
				expect(covered).toContain(next);
				named.add(next);
			}
			// Nothing more: the next drop is a new one.
			hooks.dropTrackGroups(sub.track, 1001n, 1020n, { reason: "drop" });
			expect(await drop()).toEqual([1001n, 1020n]);
		} finally {
			await sub.close();
		}
	});
}

// A skip a reader reports over a run it already gave up, both before the start, goes out over none
// of it: every report is final. The final runs reaching up to the start are still named, each as
// it was given up. Mirrors the Rust `RangeMap` of runs given up before the start.
test("lite draft-06: a skip below the start leaves the drop it covers", async () => {
	const sub = await servedSubscription({ version: Version.DRAFT_06, maxDelay: 100 });
	try {
		hooks.dropTrackGroups(sub.track, 5n, 6n, { reason: "drop" });
		await flush();
		hooks.skipTrackGroups(sub.track, 3n, 8n);
		await flush();
		sub.serve(8n);
		const response = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
		if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
		expect(response.start.start).toBe(8n);
		const drops: bigint[][] = [];
		for (let i = 0; i < 3; i++) {
			const drop = await decodeSubscribeResponse(sub.client.reader, Version.DRAFT_06);
			if (!("drop" in drop)) throw new Error("expected SUBSCRIBE_DROP");
			drops.push([drop.drop.start, drop.drop.end]);
		}
		expect(drops).toEqual([
			[3n, 5n],
			[5n, 6n],
			[6n, 8n],
		]);
	} finally {
		await sub.close();
	}
});

test("a version without the latency field serves a non-dropping budget", async () => {
	for (const version of [Version.DRAFT_01, Version.DRAFT_02]) {
		// These drafts carry no max age, which decodes as no limit: history from the oldest group,
		// whose groups never go stale, which the cursor floor then raises to the latest group.
		const sub = await servedSubscription({ version, maxDelay: null });
		try {
			expect(sub.track.subscription.peek()?.ranges).toEqual([{}]);
		} finally {
			await sub.close();
		}
	}
});

// A group parked at its tail when the budget gives up resets as too old. A FIN would tell
// the next hop the frames it already has are the whole group, and it would cache them so.
test("lite draft-05: a group parked at its tail resets as too old when it expires", async () => {
	const pair = createMockTransportPair(ALPN_05);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_05, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const frame = (ms: number) => ({ payload: new TextEncoder().encode("x"), timestamp: Timestamp.fromMillis(ms) });

	const client = await Stream.open(pair.client, { version: Version.DRAFT_05 });
	const server = await Stream.accept(pair.server, Version.DRAFT_05);
	if (!server) throw new Error("publisher never accepted the subscribe stream");
	const opened = pair.client.incomingUnidirectionalStreams.getReader();
	// Left open: its producer never finishes it.
	const open = hooks.createEmpty(track, 0n);

	try {
		void publisher.runSubscribe(
			new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0, maxDelay: 500 }),
			server,
		);
		open.writeFrame(frame(0));

		const next = await opened.read();
		if (next.done) throw new Error("publisher never opened the group stream");
		const stream = new Reader(next.value, undefined, Version.DRAFT_05);
		await stream.u53(); // stream type
		await GroupMessage.decode(stream, Version.DRAFT_05);
		await stream.u62(); // timestamp delta
		await stream.read(await stream.u53());

		// The track runs a second past group 0's successor while group 0 waits for more.
		for (const ms of [1000, 2000]) {
			const group = hooks.createEmpty(track, BigInt(ms / 1000));
			group.writeFrame(frame(ms));
			group.finish();
		}

		const end = await stream.done().then(
			() => "fin",
			(err: unknown) => err,
		);
		expect(end).toMatchObject({ code: StreamCode.Old });
	} finally {
		opened.releaseLock();
		open.finish();
		publisher.close();
		client.close();
		broadcast.close();
	}
});

// A group can go stale while its stream is still opening. Serving it must abandon the group
// without starting a write: an abandoned write rejects once the stream resets, and nothing
// would handle it (Node exits on the first unhandled rejection).
test("lite draft-05: a group that goes stale while its stream opens writes nothing", async () => {
	const unhandled: unknown[] = [];
	const onUnhandled = (reason: unknown) => unhandled.push(reason);

	const pair = createMockTransportPair(ALPN_05);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, Version.DRAFT_05, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	let requested!: () => void;
	const opening = new Promise<void>((resolve) => {
		requested = resolve;
	});
	let open!: () => void;
	const opened = new Promise<void>((resolve) => {
		open = resolve;
	});
	let writes = 0;
	const stale = new WritableStream<Uint8Array>({
		write() {
			writes++;
			throw new Error("write into an abandoned stream");
		},
	});
	spyOn(pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => {
		requested();
		await opened;
		return stale;
	});

	const client = await Stream.open(pair.client, { version: Version.DRAFT_05 });
	const server = await Stream.accept(pair.server, Version.DRAFT_05);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	try {
		process.on("unhandledRejection", onUnhandled);
		void publisher.runSubscribe(
			new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0, maxDelay: 100 }),
			server,
		);

		const write = (key: bigint, ms: number) => {
			const group = hooks.createEmpty(track, key);
			group.writeFrame({ payload: new TextEncoder().encode("frame"), timestamp: Timestamp.fromMillis(ms) });
			group.finish();
		};
		write(0n, 0);
		await opening;

		// A group beyond the edge, so group 0's reach (where group 1 begins) is provably past
		// the budget: a successor alone never convicts it.
		write(1n, 10_000);
		write(2n, 20_000);
		open();

		// The slot goes to the next open rather than carrying the stale group.
		await flush();
		expect(writes).toBe(0);
		expect(unhandled).toEqual([]);
	} finally {
		process.off("unhandledRejection", onUnhandled);
		publisher.close();
		client.close();
		broadcast.close();
		origin.close();
	}
});

function grantOf(publish: string): Grant {
	return { publish: new Path.Prefixes([Path.Prefix.parse(publish)]), subscribe: new Path.Prefixes() };
}

// The resets carrying our UNAUTHORIZED code, by message.
function unauthorizedResets(resets: { mock: { calls: unknown[][] } }): string[] {
	return resets.mock.calls
		.map(([reason]) => reason as Error)
		.filter((reason) => toStreamCode(reason) === StreamCode.Unauthorized)
		.map((reason) => reason.message);
}

// Nothing is announced before the grant it would be checked against: an ANNOUNCE_REQUEST that
// lands before the setup token is answered waits, then leaves out what the grant excludes.
test("lite draft-06: announces wait for the setup grant", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN_06);
	const origin = new OriginProducer();
	const grant = new Signal<Grant | undefined>(undefined);
	let answered = () => {};
	const ready = new Promise<void>((resolve) => {
		answered = resolve;
	});
	const publisher = new Publisher(pair.server, Version.DRAFT_06, randomHop(), origin.consume(), { grant, ready });
	const broadcastRoute = origin.route(Path.from("foo/bar"));
	const broadcast = broadcastRoute.broadcast;

	const written: Uint8Array[] = [];
	const stream = new Stream({
		version: Version.DRAFT_06,
		readable: new ReadableStream<Uint8Array>(),
		writable: new WritableStream<Uint8Array>({
			write(chunk) {
				written.push(chunk);
			},
		}),
	});
	const settle = () => clock.advance(Duration.ZERO);
	const running = publisher.runAnnounce(new AnnounceRequest(Path.empty()), stream);
	await settle();
	expect(written.length).toBe(0);

	grant.set(grantOf("baz"));
	answered();
	await settle();
	// ANNOUNCE_OK alone: the grant excludes foo/bar, so it never reaches the wire.
	const bytes = written.flatMap((chunk) => [...chunk]);
	expect(new TextDecoder().decode(new Uint8Array(bytes))).not.toContain("foo/bar");

	stream.close();
	await running;
	publisher.close();
	broadcast.close();
	origin.close();
	pair.client.close();
	pair.server.close();
});

// A local close while an announce waits on the setup grant finishes it at once, rather than
// holding the close until its deadline.
test("lite draft-06: closing while announces wait for the setup grant does not hang", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN_06);
	const origin = new OriginProducer();
	const grant = new Signal<Grant | undefined>(undefined);
	const publisher = new Publisher(pair.server, Version.DRAFT_06, randomHop(), origin.consume(), {
		grant,
		ready: new Promise<void>(() => {}),
	});

	const written: Uint8Array[] = [];
	const stream = new Stream({
		version: Version.DRAFT_06,
		readable: new ReadableStream<Uint8Array>(),
		writable: new WritableStream<Uint8Array>({
			write(chunk) {
				written.push(chunk);
			},
		}),
	});
	const running = publisher.runAnnounce(new AnnounceRequest(Path.empty()), stream);
	await clock.advance(Duration.ZERO);

	// Without any time passing.
	expect(await settlesWithin(publisher.drain(), clock)).toBe(true);
	await running;
	expect(written.length).toBe(0);

	publisher.close();
	origin.close();
	pair.client.close();
	pair.server.close();
});

// A TRACK is checked again once its broadcast and track resolve, so a shrink in between
// refuses it rather than sending TRACK_INFO the grant no longer covers.
test("lite draft-06: a grant that shrinks while a TRACK resolves refuses it", async () => {
	const pair = createMockTransportPair(ALPN_06);
	const origin = new OriginProducer();
	const handle = origin.claim(Path.from("live"));
	const requests = handle.requested();
	const grant = new Signal<Grant | undefined>(grantOf("live"));
	const publisher = new Publisher(pair.server, Version.DRAFT_06, randomHop(), origin.consume(), {
		grant,
		ready: Promise.resolve(),
	});

	const client = await Stream.open(pair.client, { version: Version.DRAFT_06 });
	const server = await Stream.accept(pair.server, Version.DRAFT_06);
	if (!server) throw new Error("publisher never accepted the track stream");

	const resets = spyOn(Writer.prototype, "reset");
	const produced = new BroadcastProducer();
	defined(produced.createTrack("video", { timescale: Timescale.MILLI }));
	try {
		const serving = publisher.runTrackInfo(new TrackMessage(Path.from("live/cam"), "video"), server);

		// The TRACK is parked resolving the broadcast when the grant shrinks.
		const request = await requests.next();
		if (request.done) throw new Error("the handler never saw the request");
		grant.set(grantOf("other"));
		request.value.serve(produced);
		await serving;

		expect(unauthorizedResets(resets)).toContain("unauthorized: live/cam");
	} finally {
		resets.mockRestore();
		produced.close();
		handle.close();
		publisher.close();
		client.close();
		origin.close();
	}
});

// A TRACK_INFO blocked on flow control when the grant shrinks is reset: the rest of the
// answer never reaches the wire once the stream drains.
test("lite draft-06: a grant that shrinks while TRACK_INFO is blocked resets it", async () => {
	const pair = createMockTransportPair(ALPN_06);
	const origin = new OriginProducer();
	const handle = origin.claim(Path.from("live"));
	const requests = handle.requested();
	const grant = new Signal<Grant | undefined>(grantOf("live"));
	const publisher = new Publisher(pair.server, Version.DRAFT_06, randomHop(), origin.consume(), {
		grant,
		ready: Promise.resolve(),
	});

	// The first write (the length prefix) parks until released.
	let release = () => {};
	const blocked = new Promise<void>((resolve) => {
		release = resolve;
	});
	let parked = () => {};
	const writing = new Promise<void>((resolve) => {
		parked = resolve;
	});
	const written: Uint8Array[] = [];
	const stream = new Stream({
		version: Version.DRAFT_06,
		readable: new ReadableStream<Uint8Array>(),
		writable: new WritableStream<Uint8Array>({
			async write(chunk) {
				parked();
				await blocked;
				written.push(chunk);
			},
		}),
	});

	const resets = spyOn(Writer.prototype, "reset");
	const produced = new BroadcastProducer();
	defined(produced.createTrack("video", { timescale: Timescale.MILLI }));
	try {
		const serving = publisher.runTrackInfo(new TrackMessage(Path.from("live/cam"), "video"), stream);
		const request = await requests.next();
		if (request.done) throw new Error("the handler never saw the request");
		request.value.serve(produced);
		await writing;

		grant.set(grantOf("other"));
		release();
		await serving;

		expect(unauthorizedResets(resets)).toContain("unauthorized: live/cam");
		// Only the in-flight length prefix; the body never followed it.
		expect(written.length).toBe(1);
	} finally {
		resets.mockRestore();
		produced.close();
		handle.close();
		publisher.close();
		origin.close();
		pair.client.close();
		pair.server.close();
	}
});

// The grant watch is armed before the first check, so a shrink that lands while the broadcast
// is still resolving resets the subscription instead of being missed for good.
test("lite draft-06: a grant that shrinks while the broadcast resolves resets the subscription", async () => {
	const pair = createMockTransportPair(ALPN_06);
	const origin = new OriginProducer();
	const handle = origin.claim(Path.from("live"));
	const requests = handle.requested();
	const grant = new Signal<Grant | undefined>(grantOf("live"));
	const publisher = new Publisher(pair.server, Version.DRAFT_06, randomHop(), origin.consume(), {
		grant,
		ready: Promise.resolve(),
	});

	const client = await Stream.open(pair.client, { version: Version.DRAFT_06 });
	const server = await Stream.accept(pair.server, Version.DRAFT_06);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	const resets = spyOn(Writer.prototype, "reset");
	const produced = new BroadcastProducer();
	try {
		const msg = new Subscribe({ id: 0n, broadcast: Path.from("live/cam"), track: "video", priority: 0 });
		const serving = publisher.runSubscribe(msg, server);

		// The subscription is parked resolving the broadcast when the grant shrinks.
		const request = await requests.next();
		if (request.done) throw new Error("the handler never saw the request");
		grant.set(grantOf("other"));
		await Promise.resolve();
		request.value.serve(produced);
		await serving;

		expect(unauthorizedResets(resets)).toContain("unauthorized: live/cam");
	} finally {
		resets.mockRestore();
		produced.close();
		handle.close();
		publisher.close();
		client.close();
		origin.close();
	}
});

// A relay answers a downstream TRACK from the copy it holds, and that TRACK keeps the copy, and so its
// upstream subscription, after the copy's last reader leaves, as a Rust `Resolving` counts as its
// track's demand while held: the SUBSCRIBE that follows the TRACK then joins the copy rather than
// asking upstream afresh.
test("lite draft-07: a relay keeps its copy's upstream subscription while a downstream TRACK holds it", async () => {
	using clock = manual();
	// Upstream: the broadcast's origin, consumed by the relay over a session.
	const upstream = createMockTransportPair(ALPN_07);
	const source = new OriginProducer();
	const broadcast = publish(source, Path.from("live"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const url = new URL("https://localhost:4443/test");
	const [session, upstreamServer] = await Promise.all([
		connectSession({ url, transport: upstream.client }),
		acceptSession({ transport: upstream.server, url, publish: source.consume() }),
	]);
	const front = new Front();
	front.serve(wireOf(session).consume(Path.from("live")));

	// Downstream: the relay's publisher, answering with the front.
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const dynamic = origin.claim(Path.from("live"));
	void (async () => {
		for await (const request of dynamic.requested()) request.serve(front.consumer);
	})();
	const publisher = new Publisher(pair.server, Version.DRAFT_07, randomHop(), origin.consume());
	const subscribed = track.demand();

	const live = front.consumer.track("video").subscribe();
	let client: Stream | undefined;
	try {
		// The reader's copy subscribes upstream.
		expect(await settlesWithin(until(subscribed.wanted, true), clock, Duration.millis(1000))).toBe(true);

		client = await Stream.open(pair.client, { version: Version.DRAFT_07 });
		const server = await Stream.accept(pair.server, Version.DRAFT_07);
		if (!server) throw new Error("the publisher never accepted the TRACK stream");
		void publisher.runTrackInfo(new TrackMessage(Path.from("live"), "video"), server);
		await TrackInfo.decode(client.reader, Version.DRAFT_07);

		live.close();
		expect(await settlesWithin(until(subscribed.wanted, false), clock, Duration.millis(1000))).toBe(false);

		client.writer.close();
		expect(await settlesWithin(until(subscribed.wanted, false), clock, Duration.millis(1000))).toBe(true);
	} finally {
		live.close();
		client?.close();
		publisher.close();
		dynamic.close();
		front.consumer.close();
		session.close();
		upstreamServer.close();
		broadcast.close();
		source.close();
		origin.close();
	}
});

// Resolve once `getter` reads `value`.
async function until(getter: Getter<boolean>, value: boolean): Promise<void> {
	while (getter.peek() !== value) await Signal.race(getter);
}

test.each([0, 1])("lite draft-07 reports the cached largest position when starting at time %s", async (start) => {
	const startGroup = BigInt(start);
	const version = Version.DRAFT_07;
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("quiet"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const group = hooks.createEmpty(track, 0n);
	group.writeFrame(textFrame("cached"));
	group.finish();
	const client = await Stream.open(pair.client, { version });
	const server = await Stream.accept(pair.server, version);
	if (!server) throw new Error("missing subscribe stream");
	const running = publisher.runSubscribe(
		replaySubscribe({
			id: 0n,
			broadcast: Path.from("quiet"),
			track: "video",
			priority: 0,
			startGroup,
		}),
		server,
	);
	try {
		const response = await decodeSubscribeResponse(client.reader, version);
		if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
		// Either time falls in group 0, the only group, which lite-07 starts at.
		expect(response.start.start).toBe(0n);
		// The group finished, so the answer says it ended.
		expect(response.start.largest).toEqual({ position: { group: 0n, frame: 0 }, ended: true });
	} finally {
		client.close();
		publisher.close();
		broadcast.close();
		origin.close();
		pair.client.close();
		pair.server.close();
		await running;
	}
});

// A relay that holds only the first group of a backlog answers with the largest its source
// reported, so a live joiner downstream starts at the newest group rather than the oldest one
// the budget serves, and says whether the source reported that group ended.
test.each(["open", "ended", "skipped"])(
	"lite draft-07 reports the source's %s largest position past what a relay holds",
	async (state) => {
		const version = Version.DRAFT_07;
		const pair = createMockTransportPair(ALPN_07);
		const origin = new OriginProducer();
		const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
		const broadcast = publish(origin, Path.from("relayed"));
		const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
		// The source answered with group 4 as its largest; only group 0 has landed.
		const ended = state === "ended";
		hooks.reportedLargest(track, { group: 4n, frame: 0 }, ended);
		if (state === "skipped") hooks.skipTrackGroups(track, 4n, 5n);
		const group = hooks.createEmpty(track, 0n);
		group.writeFrame(textFrame("oldest"));
		group.finish();
		const client = await Stream.open(pair.client, { version });
		const server = await Stream.accept(pair.server, version);
		if (!server) throw new Error("missing subscribe stream");
		const running = publisher.runSubscribe(
			replaySubscribe({ id: 0n, broadcast: Path.from("relayed"), track: "video", priority: 0, startGroup: 0n }),
			server,
		);
		try {
			const response = await decodeSubscribeResponse(client.reader, version);
			if (!("start" in response)) throw new Error("expected SUBSCRIBE_START");
			expect([response.start.start, response.start.largest]).toEqual([
				0n,
				{ position: { group: 4n, frame: 0 }, ended },
			]);
		} finally {
			client.close();
			publisher.close();
			broadcast.close();
			origin.close();
			pair.client.close();
			pair.server.close();
			await running;
		}
	},
);

for (const version of [Version.DRAFT_03, Version.DRAFT_04, Version.DRAFT_05, Version.DRAFT_06, Version.DRAFT_07]) {
	test(`Report consumes PROBE targets and observes their FIN (${version})`, async () => {
		const clock = manual();
		const pair = createMockTransportPair(ALPN_05, { stats: { estimatedSendRate: 1_000_000, smoothedRtt: 12 } });
		const publisher = new Publisher(pair.server, version, randomHop());
		const client = await Stream.open(pair.client, { version });
		const server = await Stream.accept(pair.server, version);
		if (!server) throw new Error("publisher did not accept PROBE");
		const reset = spyOn(server.writer, "reset");
		const close = spyOn(server.writer, "close");
		const serving = publisher.runProbe(server);
		try {
			await new ProbeMessage({ bitrate: 4_000_000, rtt: 20 }).encode(client.writer, version);
			await clock.advance(Duration.millis(100));
			expect((await ProbeMessage.decode(client.reader, version)).bitrate).toBe(1_000_000);
			expect(reset).not.toHaveBeenCalled();
			client.writer.close();
			await clock.advance(Duration.ZERO);
			expect(close).toHaveBeenCalled();
		} finally {
			client.close();
			server.close();
			pair.client.close();
			publisher.close();
			await serving;
			reset.mockRestore();
			close.mockRestore();
		}
	});
}

for (const version of [Version.DRAFT_05, Version.DRAFT_06, Version.DRAFT_07]) {
	test(`malformed SUBSCRIBE_UPDATE closes the session after request setup (${version})`, async () => {
		const clock = manual();
		const pair = createMockTransportPair(ALPN_05);
		const origin = new OriginProducer();
		const broadcast = publish(origin, Path.from("test"));
		const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
		const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
		const client = await Stream.open(pair.client, { version });
		const server = await Stream.accept(pair.server, version);
		if (!server) throw new Error("publisher did not accept SUBSCRIBE");
		const close = spyOn(pair.server, "close");
		const serving = publisher.runSubscribe(
			new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "video", priority: 0 }),
			server,
		);
		try {
			await clock.advance(Duration.ZERO);
			// The complete zero-length update cannot hold its required fields.
			await client.writer.write(new Uint8Array([0]));
			await clock.advance(Duration.ZERO);
			expect(close.mock.calls.some(([info]) => info?.closeCode === SessionCode.ProtocolViolation)).toBe(true);
		} finally {
			client.close();
			server.close();
			publisher.close();
			track.finish();
			track.close();
			broadcast.close();
			origin.close();
			pair.client.close();
			await serving;
			close.mockRestore();
		}
	});
}

test("lite-07 SYNCED survives an initial removal and continuous earlier-prefix churn", async () => {
	const version = Version.DRAFT_07;
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const removed = publish(origin, Path.from("z/removed"));
	const retained = publish(origin, Path.from("z/retained"));
	const entered = Promise.withResolvers<void>();
	const release = Promise.withResolvers<void>();
	let writes = 0;
	let churnEnabled = true;
	const churn: BroadcastProducer[] = [];
	// The Announce Stream stalls on its first write, and every write churns an earlier prefix.
	const create = pair.server.createUnidirectionalStream.bind(pair.server);
	pair.server.createUnidirectionalStream = async (options) => {
		const writer = (await create(options)).getWriter();
		return new WritableStream<Uint8Array>({
			async write(chunk) {
				if (writes++ === 0) {
					entered.resolve();
					await release.promise;
				}
				await writer.write(chunk);
				if (churnEnabled) {
					churn.push(publish(origin, Path.from(`a/${writes}`)));
					if (churn.length > 2) churn.shift()?.close();
				}
			},
			close: () => writer.close(),
			abort: (reason) => writer.abort(reason),
		}) as Awaited<ReturnType<typeof create>>;
	};
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const readers = new Readers(pair.client, version);
	publisher.request(false, [], [{ prefix: Path.empty(), hidden: false }]);
	try {
		await entered.promise;
		removed.close();
		release.resolve();
		const reader = await readers.next();
		if (!reader) throw new Error("the publisher never opened its Announce Stream");
		expect(await reader.u53()).toBe(DataType.Announce);
		expect(await decodeAnnounceBroadcast(reader, version)).toEqual({ status: "ok" });
		const events: AnnounceBroadcast[] = [];
		for (let i = 0; i < 8; i++) {
			const event = await decodeAnnounceBroadcast(reader, version);
			events.push(event);
			if (event.status === "synced") break;
		}
		// The claim that outlived the removal, then SYNCED.
		expect(events).toContainEqual(expect.objectContaining({ status: "start", suffix: "z/retained" }));
		expect(events.at(-1)).toEqual({ status: "synced", prefix: 0n });
		expect(events).not.toContainEqual(expect.objectContaining({ suffix: "z/removed" }));
	} finally {
		churnEnabled = false;
		publisher.close();
		retained.close();
		for (const broadcast of churn) broadcast.close();
		origin.close();
		pair.client.close();
		pair.server.close();
	}
});

test("lite-06: a datagram request failing behind the shared writer resets rather than ends", async () => {
	const version = Version.DRAFT_06;
	const pair = createMockTransportPair(ALPN_06);
	// The legacy API's one session queue, stalled on its first write.
	let writes = 0;
	const stall = Promise.withResolvers<void>();
	Object.defineProperty(pair.server.datagrams, "writable", {
		value: new WritableStream<Uint8Array>({
			write() {
				writes++;
				return writes === 1 ? stall.promise : undefined;
			},
		}),
	});
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const first = defined(broadcast.createDatagrams("a"));
	const second = defined(broadcast.createDatagrams("b"));

	const subscribe = async (id: bigint, track: string) => {
		const client = await Stream.open(pair.client, { version });
		const server = await Stream.accept(pair.server, version);
		if (!server) throw new Error("publisher never accepted the subscribe stream");
		void publisher.runSubscribe(new Subscribe({ id, broadcast: Path.from("test"), track, priority: 0 }), server);
		expect("start" in (await decodeSubscribeResponse(client.reader, version))).toBe(true);
		return client;
	};
	const settle = async () => {
		for (let i = 0; i < 20; i++) await new Promise((resolve) => setImmediate(resolve));
	};
	const a = await subscribe(0n, "a");
	const b = await subscribe(1n, "b");
	try {
		first.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(0xaa) });
		while (writes === 0) await settle();
		// The second request now waits on the writer the first one holds.
		second.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(0xbb) });
		await settle();
		// A SUBSCRIBE_UPDATE holding only its priority fails decoding, while the stream stays open.
		await b.writer.u53(1);
		await b.writer.u8(0);
		await expect(decodeSubscribeResponse(b.reader, version)).rejects.toThrow();
	} finally {
		stall.resolve();
		a.close();
		b.close();
		publisher.close();
		origin.close();
		pair.client.close();
		pair.server.close();
	}
});

// A lite-05/06 publisher of broadcast "test", recording the datagrams it sends.
function legacyPublisher(version: Version) {
	const pair = createMockTransportPair(version === Version.DRAFT_06 ? ALPN_06 : ALPN_05);
	const sent: Uint8Array[] = [];
	const firstDatagram = Promise.withResolvers<void>();
	Object.defineProperty(pair.server.datagrams, "writable", {
		value: new WritableStream<Uint8Array>({
			write(chunk) {
				sent.push(chunk);
				firstDatagram.resolve();
			},
		}),
	});
	const origin = new OriginProducer();
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const broadcast = publish(origin, Path.from("test"));
	const streams: Stream[] = [];
	return {
		sent,
		broadcast,
		// Send a TRACK for "events" and read its TRACK_INFO.
		async track() {
			const track = await Stream.open(pair.client, { version });
			streams.push(track);
			const server = await Stream.accept(pair.server, version);
			if (!server) throw new Error("publisher never accepted the track stream");
			void publisher.runTrackInfo(new TrackMessage(Path.from("test"), "events"), server);
			await TrackInfo.decode(track.reader, version);
		},
		// SUBSCRIBE to "events" and wait for its first datagram.
		async subscribe(priority: number) {
			const subscribe = await Stream.open(pair.client, { version });
			streams.push(subscribe);
			const server = await Stream.accept(pair.server, version);
			if (!server) throw new Error("publisher never accepted the subscribe stream");
			void publisher.runSubscribe(
				new Subscribe({ id: 0n, broadcast: Path.from("test"), track: "events", priority }),
				server,
			);
			await firstDatagram.promise;
		},
		close() {
			for (const stream of streams) stream.close();
			publisher.close();
			origin.close();
			pair.client.close();
			pair.server.close();
		},
	};
}

// Lite-05/06: a requester reads TRACK_INFO as the name being accepted, and its SUBSCRIBE, on a
// stream of its own, can arrive after a datagram written meanwhile. That SUBSCRIBE still sends
// it, whether the datagram track answered the TRACK or rides beside a stream track of the name,
// and the hold adds no demand of its own.
for (const version of [Version.DRAFT_05, Version.DRAFT_06]) {
	const label = version === Version.DRAFT_06 ? "lite-06" : "lite-05";
	for (const stream of [false, true]) {
		test(`${label}, stream track ${stream}: a SUBSCRIBE sends the datagrams written since its TRACK_INFO`, async () => {
			using _clock = manual();
			const legacy = legacyPublisher(version);
			try {
				const datagrams = defined(legacy.broadcast.createDatagrams("events"));
				if (stream) defined(legacy.broadcast.createTrack("events", { timescale: Timescale.MILLI }));
				await legacy.track();
				datagrams.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(0xaa) });
				await legacy.subscribe(-5);
				expect(legacy.sent.length).toBe(1);
				// Beside a stream track, only the SUBSCRIBE asks for the datagrams.
				if (stream) expect(datagrams.priority.peek()).toBe(-5);
			} finally {
				legacy.close();
			}
		});
	}

	// With two TRACKs of one name open, a SUBSCRIBE reads from the older answer, so a datagram
	// written between the two still reaches the SUBSCRIBE of the first.
	test(`${label}: a SUBSCRIBE reads from the oldest hold`, async () => {
		using _clock = manual();
		const legacy = legacyPublisher(version);
		try {
			const datagrams = defined(legacy.broadcast.createDatagrams("events"));
			await legacy.track();
			datagrams.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(0xaa) });
			await legacy.track();
			await legacy.subscribe(0);
			expect(legacy.sent.length).toBe(1);
		} finally {
			legacy.close();
		}
	});

	// A hold reads the datagram track that answered its TRACK. Once that track is replaced, a
	// SUBSCRIBE reads the replacement, even while the older TRACK stays open.
	test(`${label}: a SUBSCRIBE reads the current datagram track past an older hold`, async () => {
		using _clock = manual();
		const legacy = legacyPublisher(version);
		try {
			const first = defined(legacy.broadcast.createDatagrams("events"));
			await legacy.track();
			first.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(0xaa) });
			first.finish();
			const current = defined(legacy.broadcast.createDatagrams("events"));
			await legacy.track();
			current.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(0xbb) });
			await legacy.subscribe(0);
			expect(legacy.sent.length).toBe(1);
			expect(legacy.sent[0]?.at(-1)).toBe(0xbb);
		} finally {
			legacy.close();
		}
	});
}

// A lite-07 publisher whose Announce Stream the test reads as the subscriber, having asked for
// `prefix` with the first ANNOUNCE_REQUEST.
function routedAnswer(origin: OriginProducer, grant?: Signal<Grant | undefined>, prefix = Path.empty()) {
	const version = Version.DRAFT_07;
	const pair = createMockTransportPair(ALPN_07);
	const auth = grant && { grant, ready: Promise.resolve() };
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume(), auth);
	const readers = new Readers(pair.client, version);
	const reader = (async () => {
		const stream = await readers.next();
		if (!stream) throw new Error("the publisher never opened its Announce Stream");
		expect(await stream.u53()).toBe(DataType.Announce);
		return stream;
	})();
	publisher.request(false, [], [{ prefix, hidden: false }]);
	const next = async () => decodeAnnounceBroadcast(await reader, version);
	return {
		publisher,
		next,
		// The next ANNOUNCE_REQUEST, as the session hands the publisher each one the peer sends.
		request: (remove: bigint[], add: Path.Valid[]) =>
			publisher.request(
				false,
				remove,
				add.map((prefix) => ({ prefix, hidden: false })),
			),
		ok: async () => expect(await next()).toEqual({ status: "ok" }),
		// Whether the stream finished: the publisher left the session.
		finished: async () => (await reader).done(),
		close: () => {
			publisher.close();
			pair.client.close();
			pair.server.close();
		},
	};
}

test("scoped announce forwarding leaves unrelated claims untouched across a burst and withdrawal", async () => {
	const origin = new OriginProducer();
	const room = origin.scope(Path.from("room"), Path.Prefixes.all());
	const held = Path.from("room/held");
	origin.route(held);
	const table = wireOf(origin.consume()).advertised;
	const row = defined(table.peek()?.get(held));
	const { next, ok, close } = routedAnswer(room);
	try {
		await ok();
		expect(await next()).toMatchObject({ status: "start", suffix: "held" });
		expect(await next()).toEqual({ status: "synced", prefix: 0n });
		const reads = countReads(row[0]);
		const added = room.claim(Path.from("new"));
		added.setCost(3n);
		room.claim(Path.from("transient")).close();
		expect(await next()).toMatchObject({ status: "start", suffix: "new", claim: { cost: 3n } });
		added.close();
		expect(await next()).toEqual({ status: "endedId", id: 1n, lost: false });
		expect(table.peek()?.get(held)).toBe(row);
		expect(reads()).toBe(0);
	} finally {
		close();
		origin.close();
	}
});

test("a lite-07 answer carries this origin's claims", async () => {
	const origin = new OriginProducer();
	const cam = publish(origin, Path.from("cam"));
	const { next, ok, close } = routedAnswer(origin);
	try {
		await ok();
		// An endpoint sends claims and never a route: each at no cost, at the top priority.
		expect(await next()).toMatchObject({ status: "start", suffix: "cam", claim: ownClaim(0n) });
		expect(await next()).toEqual({ status: "synced", prefix: 0n });

		const mic = publish(origin, Path.from("mic"));
		expect(await next()).toMatchObject({ status: "start", suffix: "mic" });
		cam.close();
		expect(await next()).toEqual({ status: "endedId", id: 0n, lost: false });
		mic.close();
		expect(await next()).toEqual({ status: "endedId", id: 1n, lost: false });

		const again = publish(origin, Path.from("again"));
		expect(await next()).toMatchObject({ status: "start", suffix: "again" });
		again.close();
	} finally {
		close();
		origin.close();
	}
});

// Another broadcast at the path, without an identity, is another identity, so another claim:
// started before the one it replaces ends, so the peer sees the broadcast restart.
test("a lite-07 republish starts the next claim before ending the last", async () => {
	const origin = new OriginProducer();
	const old = publish(origin, Path.from("cam"));
	const { next, ok, close } = routedAnswer(origin);
	try {
		await ok();
		const first = await next();
		expect(first).toMatchObject({ status: "start", suffix: "cam" });
		expect(await next()).toEqual({ status: "synced", prefix: 0n });

		const republished = publish(origin, Path.from("cam"));
		const second = await next();
		expect(second).toMatchObject({ status: "start", suffix: "cam" });
		if (first.status !== "start" || second.status !== "start") throw new Error("two claims");
		expect(second.identity).not.toBe(first.identity);
		expect(await next()).toEqual({ status: "endedId", id: 0n, lost: false });
		republished.close();
	} finally {
		old.close();
		close();
		origin.close();
	}
});

// The peer edits the prefixes it asks for. Each added prefix takes the next Prefix ID, and its
// claims' paths are the session's, whatever the prefix.
test("a lite-07 edit answers each added prefix under its own Prefix ID", async () => {
	const origin = new OriginProducer();
	const cam = publish(origin, Path.from("a/cam"));
	const mic = publish(origin, Path.from("b/mic"));
	const { next, ok, request, close } = routedAnswer(origin, undefined, Path.from("a"));
	try {
		await ok();
		expect(await next()).toMatchObject({ status: "start", suffix: "a/cam" });
		expect(await next()).toEqual({ status: "synced", prefix: 0n });

		// Adding `b` leaves what `a` covers as it stands: nothing of it is sent again.
		request([], [Path.from("b")]);
		await ok();
		expect(await next()).toMatchObject({ status: "start", suffix: "b/mic" });
		expect(await next()).toEqual({ status: "synced", prefix: 1n });

		// Removing `a` drops its claims with the answer, which names nothing: both ends drop them there.
		request([0n], []);
		await ok();
		cam.close();
		const late = publish(origin, Path.from("b/late"));
		expect(await next()).toMatchObject({ status: "start", suffix: "b/late" });
		late.close();
	} finally {
		cam.close();
		mic.close();
		close();
		origin.close();
	}
});

// A prefix wider than our grant is answered region by region: a claim above a granted region is
// presented at the region, which the grant covers, and nothing outside the grant is told. A grant
// change is answered before the ANNOUNCE_OK of the next edit, even one that changes nothing.
test("a lite-07 prefix wider than the grant is answered region by region", async () => {
	const origin = new OriginProducer();
	const regions = (...paths: string[]): Grant => ({
		publish: Path.Prefixes.parse(paths),
		subscribe: new Path.Prefixes(),
	});
	const grant = new Signal<Grant | undefined>(regions("a/b"));
	const broadcasts = ["a", "a/b/x", "c/y", "d/z"].map((path) => publish(origin, Path.from(path)));
	const { next, ok, request, close } = routedAnswer(origin, grant);
	const until = async (status: AnnounceBroadcast["status"]) => {
		const msgs: AnnounceBroadcast[] = [];
		for (;;) {
			const msg = await next();
			msgs.push(msg);
			if (msg.status === status) return msgs;
		}
	};
	const started = (msgs: AnnounceBroadcast[]) =>
		msgs.flatMap((msg) => (msg.status === "start" ? [`${msg.suffix} above ${msg.claim.above}`] : [])).sort();
	try {
		await ok();
		const first = await until("synced");
		// `a` covers the region from one segment above it; `c/y` and `d/z` lie outside.
		expect(started(first)).toEqual(["a/b above 1", "a/b/x above 0"]);

		// The grant widens to `c`; the edit after it changes nothing, and its answer follows `c/y`.
		grant.set(regions("a/b", "c"));
		request([], []);
		const widened = await until("ok");
		expect(started(widened)).toEqual(["c/y above 0"]);

		// Widened to `a`, the claim at `a` is no longer presented at `a/b` but at its own path:
		// lost where it was, since its publisher never withdrew it, and `a/b/x` stays.
		grant.set(regions("a", "c"));
		request([], []);
		const moved = await until("ok");
		expect(started(moved)).toEqual(["a above 0"]);
		expect(moved.filter((msg) => msg.status === "endedId")).toEqual([{ status: "endedId", id: 0n, lost: true }]);
	} finally {
		for (const broadcast of broadcasts) broadcast.close();
		close();
		origin.close();
	}
});

// A granted prefix no path can name, its escaped slashes passing the wire depth, holds no region:
// a claim above it is not presented there, which the wire could not carry, and the session stays up.
test("a lite-07 granted prefix no path can name presents nothing", async () => {
	const origin = new OriginProducer();
	const unnamed = `a/x${"\\/x".repeat(31)}`;
	const grant = new Signal<Grant | undefined>({
		publish: Path.Prefixes.parse([unnamed, "c"]),
		subscribe: new Path.Prefixes(),
	});
	const broadcasts = ["a", "c/y"].map((path) => publish(origin, Path.from(path)));
	const { next, ok, close } = routedAnswer(origin, grant);
	try {
		await ok();
		const msgs: AnnounceBroadcast[] = [];
		for (;;) {
			const msg = await next();
			msgs.push(msg);
			if (msg.status === "synced") break;
		}
		expect(msgs.flatMap((msg) => (msg.status === "start" ? [msg.suffix] : []))).toEqual([Path.from("c/y")]);
	} finally {
		for (const broadcast of broadcasts) broadcast.close();
		close();
		origin.close();
	}
});

// A claim above the grant is shown at the granted prefix, whichever prefix above it the peer
// asks for, and one outside the grant stays hidden.
test("a lite-07 claim above the grant is shown at the granted prefix", async () => {
	for (const asked of ["", "a"]) {
		const origin = new OriginProducer();
		const grant = new Signal<Grant | undefined>({
			publish: Path.Prefixes.parse(["a/x"]),
			subscribe: new Path.Prefixes(),
		});
		const broadcasts = ["a", "a/x/y", "b"].map((path) => publish(origin, Path.from(path)));
		const { next, ok, close } = routedAnswer(origin, grant, Path.from(asked));
		try {
			await ok();
			const msgs: AnnounceBroadcast[] = [];
			for (;;) {
				const msg = await next();
				msgs.push(msg);
				if (msg.status === "synced") break;
			}
			const told = msgs.flatMap((msg) =>
				msg.status === "start" ? [`${msg.suffix} above ${msg.claim.above}`] : [],
			);
			expect(told.sort()).toEqual(["a/x above 1", "a/x/y above 0"]);
		} finally {
			for (const broadcast of broadcasts) broadcast.close();
			close();
			origin.close();
		}
	}
});

// A scoped claim is shown only where its scope and the grant share a path: one at `a` scoped to
// `a/q/x` serves something `a` or `a/q` grants, and nothing `a/r` does.
test("a lite-07 scoped claim sharing no path with the grant is hidden", async () => {
	// Filed at its scope, the claim is shown there, however much wider the grant is.
	const cases: [string, string[]][] = [
		["a/r", []],
		["a/q", ["a/q/x"]],
		["a", ["a/q/x"]],
	];
	for (const [granted, told] of cases) {
		const origin = new OriginProducer();
		const grant = new Signal<Grant | undefined>({
			publish: Path.Prefixes.parse([granted]),
			subscribe: new Path.Prefixes(),
		});
		const scoped = origin.scope(Path.empty(), Path.Prefixes.parse(["a/q/x"]));
		const claim = scoped.claim(Path.from("a"));
		const { next, ok, close } = routedAnswer(origin, grant);
		try {
			await ok();
			const msgs: AnnounceBroadcast[] = [];
			for (;;) {
				const msg = await next();
				msgs.push(msg);
				if (msg.status === "synced") break;
			}
			expect(msgs.flatMap((msg) => (msg.status === "start" ? [msg.suffix] : []))).toEqual(
				told.map((path) => Path.from(path)),
			);
		} finally {
			claim.close();
			close();
			origin.close();
		}
	}
});

// A claim filed at a handle's root, above it, covers all of what the handle shows: through an
// origin rooted there it is no more above the path than the path is deep.
test("a lite-07 claim filed above the handle's root is no more above than the path", async () => {
	const origin = new OriginProducer();
	const claim = origin.scope(Path.empty(), Path.Prefixes.parse(["room"])).claim(Path.empty());
	const { next, ok, close } = routedAnswer(origin.scope(Path.from("room"), Path.Prefixes.parse([""])));
	try {
		await ok();
		const msgs: AnnounceBroadcast[] = [];
		for (;;) {
			const msg = await next();
			msgs.push(msg);
			if (msg.status === "synced") break;
		}
		const told = msgs.flatMap((msg) => (msg.status === "start" ? [`${msg.suffix} above ${msg.claim.above}`] : []));
		expect(told).toEqual([" above 0"]);
	} finally {
		claim.close();
		close();
		origin.close();
	}
});

// A handle limited to exact `room` shows a lite-07 peer the claim at `room`, never the one beneath it.
test("a lite-07 answer through an exact scope shows no claim beneath its paths", async () => {
	const origin = new OriginProducer();
	const room = origin.claim(Path.from("room"));
	const beneath = origin.claim(Path.from("room/private"));
	const { next, ok, close } = routedAnswer(origin.scopeExact(Path.empty(), [Path.from("room")]));
	try {
		await ok();
		const msgs: AnnounceBroadcast[] = [];
		for (;;) {
			const msg = await next();
			msgs.push(msg);
			if (msg.status === "synced") break;
		}
		const told = msgs.flatMap((msg) => (msg.status === "start" ? [`${msg.suffix} above ${msg.claim.above}`] : []));
		expect(told).toEqual(["room above 0"]);
	} finally {
		room.close();
		beneath.close();
		close();
		origin.close();
	}
});

// The claim at exact `room` is not shown at a prefix asked beneath it, which the handle never
// reaches, whatever the grant; between nested exact paths it is, since it serves the deeper one.
test("a lite-07 answer through an exact scope shows no covering claim beneath its paths", async () => {
	const cases: [string[], string, string | undefined, string[]][] = [
		[["room"], "room/private", undefined, []],
		[["room"], "room", undefined, ["room above 0"]],
		[["room"], "", "room/private", []],
		[["room", "room/a/b"], "room/a", undefined, ["room/a above 1"]],
		[["room", "room/a/b"], "room/a/b/c", undefined, []],
		[["room", "room/a/b"], "room/x", undefined, []],
	];
	for (const [paths, asked, granted, told] of cases) {
		for (const published of [false, true]) {
			const origin = new OriginProducer();
			const room = published ? publish(origin, Path.from("room")) : origin.claim(Path.from("room"));
			const grant = granted === undefined ? undefined : new Signal<Grant | undefined>(grantOf(granted));
			const exact = origin.scopeExact(
				Path.empty(),
				paths.map((path) => Path.from(path)),
			);
			const { next, ok, close } = routedAnswer(exact, grant, Path.from(asked));
			try {
				await ok();
				const starts: string[] = [];
				for (let msg = await next(); msg.status !== "synced"; msg = await next()) {
					if (msg.status === "start") starts.push(`${msg.suffix} above ${msg.claim.above}`);
				}
				expect([paths, asked, starts]).toEqual([paths, asked, told]);
			} finally {
				room.close();
				close();
				origin.close();
			}
		}
	}
});

// The same before lite-07, for a prefix scope too.
test.each([Version.DRAFT_05, Version.DRAFT_06])(
	"a scope shows no covering claim where it reaches nothing (version %s)",
	async (version) => {
		using clock = manual();
		const exact = (...paths: string[]) => ({ paths, exact: true });
		const prefixes = (...paths: string[]) => ({ paths, exact: false });
		const cases: [{ paths: string[]; exact: boolean }, string, boolean][] = [
			[exact("room"), "room/private", false],
			[exact("room"), "room", true],
			[exact("room", "room/a/b"), "room/a", true],
			[exact("room", "room/a/b"), "room/a/b/c", false],
			[prefixes("room/a"), "room/private", false],
			[prefixes("room/a"), "room/a/b", true],
		];
		for (const [scope, asked, told] of cases) {
			const pair = createMockTransportPair(version === Version.DRAFT_06 ? ALPN_06 : ALPN_05);
			const origin = new OriginProducer();
			const room = origin.claim(Path.from("t/room"));
			const paths = scope.paths.map((path) => Path.from(path));
			const scoped = scope.exact
				? origin.scopeExact(Path.from("t"), paths)
				: origin.scope(Path.from("t"), Path.Prefixes.parse(paths));
			const publisher = new Publisher(pair.server, version, randomHop(), scoped.consume());
			const messages = new TransformStream<Uint8Array, Uint8Array>(undefined, undefined, { highWaterMark: 64 });
			const stream = new Stream({
				version,
				readable: new ReadableStream<Uint8Array>(),
				writable: messages.writable,
			});
			const reader = messages.readable.getReader();
			let written = 0;
			void (async () => {
				for (let chunk = await reader.read(); !chunk.done; chunk = await reader.read())
					written += chunk.value.length;
			})();
			const running = publisher.runAnnounce(new AnnounceRequest(Path.from(asked)), stream);
			await clock.advance(Duration.ZERO);
			const before = written;
			// Withdrawing the claim writes its end, so only a peer that was told of it hears more.
			room.close();
			await clock.advance(Duration.millis(1000));
			expect([scope, asked, written > before]).toEqual([scope, asked, told]);
			stream.close();
			await running;
			publisher.close();
			origin.close();
			pair.client.close();
			pair.server.close();
		}
	},
);

// A claim from an exact scope covering the asked prefix from above is shown only when it serves a
// path there that the publishing scope may ask for, as Rust's cursor rooted there shows it.
test.each([Version.DRAFT_05, Version.DRAFT_06])(
	"a covering exact claim is shown only where it serves the publishing scope (version %s)",
	async (version) => {
		using clock = manual();
		// What the claim's scope and the publishing scope are limited to, and whether a peer asking
		// for `room/a` is told the claim.
		const cases: [string[], string[], boolean][] = [
			[["room", "room/a"], ["room", "room/a/b"], false],
			[["room", "room/a"], ["room", "room/a"], true],
		];
		for (const [claimed, publishing, told] of cases) {
			const pair = createMockTransportPair(version === Version.DRAFT_06 ? ALPN_06 : ALPN_05);
			const origin = new OriginProducer();
			const room = origin
				.scopeExact(
					Path.from("t"),
					claimed.map((path) => Path.from(path)),
				)
				.claim(Path.from("room"));
			const scoped = origin.scopeExact(
				Path.from("t"),
				publishing.map((path) => Path.from(path)),
			);
			const publisher = new Publisher(pair.server, version, randomHop(), scoped.consume());
			const messages = new TransformStream<Uint8Array, Uint8Array>(undefined, undefined, { highWaterMark: 64 });
			const stream = new Stream({
				version,
				readable: new ReadableStream<Uint8Array>(),
				writable: messages.writable,
			});
			const reader = messages.readable.getReader();
			let written = 0;
			void (async () => {
				for (let chunk = await reader.read(); !chunk.done; chunk = await reader.read())
					written += chunk.value.length;
			})();
			const running = publisher.runAnnounce(new AnnounceRequest(Path.from("room/a")), stream);
			await clock.advance(Duration.ZERO);
			const before = written;
			// Withdrawing the claim writes its end, so only a peer that was told of it hears more.
			room.close();
			await clock.advance(Duration.millis(1000));
			expect([claimed, publishing, written > before]).toEqual([claimed, publishing, told]);
			stream.close();
			await running;
			publisher.close();
			origin.close();
			pair.client.close();
			pair.server.close();
		}
	},
);

// Claimed at `room` itself, the claim serves `room/a/b` too, and is filed at both.
test.each([Version.DRAFT_05, Version.DRAFT_06])(
	"a claim from an exact scope is shown at each exact path it serves (version %s)",
	async (version) => {
		using clock = manual();
		for (const [root, asked, told] of [
			["", "room/a/b", true],
			["room/a", "b", true],
			["", "room", true],
			["", "room/a/x", false],
			["room/a", "x", false],
		] as const) {
			const pair = createMockTransportPair(version === Version.DRAFT_06 ? ALPN_06 : ALPN_05);
			const origin = new OriginProducer();
			const claim = origin
				.scopeExact(Path.empty(), [Path.from("room"), Path.from("room/a/b")])
				.claim(Path.from("room"));
			const served = origin.scope(Path.from(root), Path.Prefixes.all());
			const publisher = new Publisher(pair.server, version, randomHop(), served.consume());
			const messages = new TransformStream<Uint8Array, Uint8Array>(undefined, undefined, { highWaterMark: 64 });
			const stream = new Stream({
				version,
				readable: new ReadableStream<Uint8Array>(),
				writable: messages.writable,
			});
			const reader = messages.readable.getReader();
			let written = 0;
			void (async () => {
				for (let chunk = await reader.read(); !chunk.done; chunk = await reader.read())
					written += chunk.value.length;
			})();
			const running = publisher.runAnnounce(new AnnounceRequest(Path.from(asked)), stream);
			await clock.advance(Duration.ZERO);
			const before = written;
			// Withdrawing the claim writes its end, so only a peer that was told of it hears more.
			claim.close();
			await clock.advance(Duration.millis(1000));
			expect([root, asked, written > before]).toEqual([root, asked, told]);
			stream.close();
			await running;
			publisher.close();
			origin.close();
			pair.client.close();
			pair.server.close();
		}
	},
);

// A broadcast from an exact scope claims nothing beneath its own path, so a peer asking there is
// shown the broader claim its request resolves to.
test("a lite-07 answer beneath a broadcast from an exact scope shows the broader claim", async () => {
	for (const [limited, asked, shown] of [
		[true, "room/x", "claim"],
		[true, "room", "room"],
		[false, "room/x", "room"],
	] as const) {
		const origin = new OriginProducer();
		const claim = origin.claim(Path.empty());
		const handle = limited ? origin.scopeExact(Path.empty(), [Path.from("room")]) : origin;
		const room = handle.route(Path.from("room"));
		const { next, ok, close } = routedAnswer(origin, undefined, Path.from(asked));
		try {
			await ok();
			const { identity } = shown === "claim" ? claim : room;
			expect(await next()).toMatchObject({ status: "start", suffix: asked, identity });
			expect(await next()).toEqual({ status: "synced", prefix: 0n });
		} finally {
			room.close();
			claim.close();
			close();
			origin.close();
		}
	}
});

// A claim from an exact scope is shown to a lite-07 peer at each exact path it is filed at, as
// many segments above it as it lies beneath the claim's prefix, and only where it serves a path the
// peer may ask for. Mirrors the Rust `a_claim_through_exact_paths_is_told_at_each_on_lite07`.
test("a lite-07 answer shows a claim from an exact scope at each of its paths", async () => {
	for (const [root, asked, told] of [
		["", "", ["room above 0", "room/a/b above 2"]],
		["", "room", ["room above 0", "room/a/b above 2"]],
		["", "room/a", ["room/a/b above 2"]],
		["", "room/a/b", ["room/a/b above 2"]],
		["", "room/b", []],
		// No more above than the path is beneath the handle's root.
		["room/a", "", ["b above 1"]],
		["room/a/b", "", [" above 0"]],
	] as const) {
		const origin = new OriginProducer();
		const exact = origin.scopeExact(Path.empty(), [Path.from("room"), Path.from("room/a/b")]);
		const claim = exact.claim(Path.from("room"));
		const served = origin.scope(Path.from(root), Path.Prefixes.all());
		const { next, ok, close } = routedAnswer(served, undefined, Path.from(asked));
		try {
			await ok();
			const starts: string[] = [];
			for (let msg = await next(); msg.status !== "synced"; msg = await next()) {
				if (msg.status === "start") starts.push(`${msg.suffix} above ${msg.claim.above}`);
			}
			expect([root, asked, starts.sort()]).toEqual([root, asked, [...told]]);
		} finally {
			claim.close();
			close();
			origin.close();
		}
	}
});

// A peer answered through a scope limited to exact `room/y` is shown nothing of a claim through
// exact `room`, which serves nothing it may ask for. Mirrors the Rust `disjoint` on lite-07.
test("a lite-07 answer shows no claim from a disjoint exact scope", async () => {
	const origin = new OriginProducer();
	const claim = origin.scopeExact(Path.empty(), [Path.from("room")]).claim(Path.empty());
	const answered = origin.scopeExact(Path.empty(), [Path.from("room/y")]);
	const { next, ok, close } = routedAnswer(answered);
	try {
		await ok();
		expect(await next()).toEqual({ status: "synced", prefix: 0n });
	} finally {
		claim.close();
		close();
		origin.close();
	}
});

// Of claims filed at one grant, the most specific one is shown wherever they meet, however cheap
// or deep the broader one is filed, as a request there resolves.
test("a lite-07 answer shows the most specific of the claims filed at a grant", async () => {
	// The narrow claim at `a` is granted `a/b`; the cheaper root claim is filed at `broadGrant`.
	const cases: [string, string][] = [
		["a/b", "a/b above 1"],
		["a/b/c", "a/b/c above 2"],
	];
	for (const [broadGrant, told] of cases) {
		const origin = new OriginProducer();
		const scoped = (prefix: string) => origin.scope(Path.empty(), Path.Prefixes.parse([prefix]));
		const narrow = scoped("a/b").claim(Path.from("a"), { cost: 1n });
		const broad = scoped(broadGrant).claim(Path.empty(), { cost: 0n });
		const asked = Path.from(broadGrant);
		const { next, ok, close } = routedAnswer(origin, undefined, asked);
		try {
			await ok();
			const msgs: AnnounceBroadcast[] = [];
			for (;;) {
				const msg = await next();
				msgs.push(msg);
				if (msg.status === "synced") break;
			}
			const starts = msgs.flatMap((msg) => (msg.status === "start" ? [msg] : []));
			expect(starts.map((msg) => `${msg.suffix} above ${msg.claim.above}`)).toEqual([told]);
			expect(starts.map((msg) => msg.identity)).toEqual([narrow.identity]);

			// A request there resolves through the same claim.
			const request = origin.consume().request(Path.join(asked, Path.from("x")));
			expect(await askedFirst(Path.join(asked, Path.from("x")), [narrow, broad])).toBe(narrow);
			request.close();
		} finally {
			narrow.close();
			broad.close();
			close();
			origin.close();
		}
	}
});

// Claims of one prefix filed above and below a handle's root that tie on rank hash on the root,
// as a request for it resolves, though the handle shows both at its root: the answer carries
// what the request takes, whichever claim is newer.
test("a lite-07 rooted answer shows the claim a request for its root takes", async () => {
	const root = Path.from("src/a/b");
	for (const [i, swap] of [...Array(16).keys()].flatMap((i) => [[i, false] as const, [i, true] as const])) {
		const origin = new OriginProducer();
		// Names whose hash order differs between paths.
		const pair = [`cam${i * 7}`, `pub${i * 13}`];
		const names = swap ? pair.toReversed() : pair;
		const identity = (name: string) => ({ id: Identity.parse(name), epoch: 0n });
		const shallow = origin.claim(Path.from("src"), { identity: identity(names[0]) });
		const deep = origin
			.scope(Path.empty(), Path.Prefixes.parse(["src/a"]))
			.claim(Path.from("src"), { identity: identity(names[1]) });
		const { next, ok, close } = routedAnswer(origin.scope(root, Path.Prefixes.parse([""])));
		try {
			await ok();
			const msgs: AnnounceBroadcast[] = [];
			for (;;) {
				const msg = await next();
				msgs.push(msg);
				if (msg.status === "synced") break;
			}
			const starts = msgs.flatMap((msg) => (msg.status === "start" ? [msg.identity] : []));
			const request = origin.consume().request(root);
			const which = (await askedFirst(root, [shallow, deep])).identity;
			expect(starts).toEqual([which]);
			request.close();
		} finally {
			shallow.close();
			deep.close();
			close();
			origin.close();
		}
	}
});

// Read beneath a handle's root, claims of one prefix filed above and at the root that tie on rank
// hash on the absolute path read, as a request for it resolves, not on the path from the root:
// the answer carries the claim the request takes.
test("a lite-07 rooted answer beneath its root shows the claim a request for that path takes", async () => {
	const root = Path.from("src/a");
	for (const [i, swap] of [...Array(16).keys()].flatMap((i) => [[i, false] as const, [i, true] as const])) {
		const origin = new OriginProducer();
		// Names whose hash order differs between the absolute path and the path from the root.
		const pair = [`cam${i * 7}`, `pub${i * 13}`];
		const names = swap ? pair.toReversed() : pair;
		const identity = (name: string) => ({ id: Identity.parse(name), epoch: 0n });
		const shallow = origin.claim(Path.from("src"), { identity: identity(names[0]) });
		const deep = origin
			.scope(Path.empty(), Path.Prefixes.parse(["src/a"]))
			.claim(Path.from("src"), { identity: identity(names[1]) });
		const { next, ok, close } = routedAnswer(
			origin.scope(root, Path.Prefixes.parse([""])),
			undefined,
			Path.from("x"),
		);
		try {
			await ok();
			const msgs: AnnounceBroadcast[] = [];
			for (;;) {
				const msg = await next();
				msgs.push(msg);
				if (msg.status === "synced") break;
			}
			const starts = msgs.flatMap((msg) => (msg.status === "start" ? [msg.identity] : []));
			const request = origin.consume().request(Path.from("src/a/x"));
			const which = (await askedFirst(Path.from("src/a/x"), [shallow, deep])).identity;
			expect(starts).toEqual([which]);
			request.close();
		} finally {
			shallow.close();
			deep.close();
			close();
			origin.close();
		}
	}
});

// A broadcast published above a handle's root serves only its own path, so a costlier claim of the
// same prefix filed at the root, which serves it, is the one the answer carries, as a request for
// the root takes it.
test("a lite-07 rooted answer passes over a broadcast published above its root", async () => {
	const origin = new OriginProducer();
	const broadcast = publish(origin, Path.from("src"));
	const filed = origin.scope(Path.empty(), Path.Prefixes.parse(["src/a"])).claim(Path.from("src"), { cost: 5n });
	const { next, ok, close } = routedAnswer(origin.scope(Path.from("src/a"), Path.Prefixes.parse([""])));
	try {
		await ok();
		const msgs: AnnounceBroadcast[] = [];
		for (;;) {
			const msg = await next();
			msgs.push(msg);
			if (msg.status === "synced") break;
		}
		const starts = msgs.flatMap((msg) => (msg.status === "start" ? [msg.identity] : []));
		expect(starts).toEqual([filed.identity]);
		const request = origin.consume().request(Path.from("src/a"));
		await askedFirst(Path.from("src/a"), [filed]);
		request.close();
	} finally {
		broadcast.close();
		filed.close();
		close();
		origin.close();
	}
});

// Through a handle rooted beneath both filings, a broader claim filed above the root still gives
// way to a more specific one filed beneath it, as a request there resolves.
test("a lite-07 rooted answer shows the most specific claim filed on either side of its root", async () => {
	const origin = new OriginProducer();
	const scoped = (prefix: string) => origin.scope(Path.empty(), Path.Prefixes.parse([prefix]));
	const broad = scoped("a").claim(Path.empty(), { cost: 0n });
	const narrow = scoped("a/b/c/d").claim(Path.from("a"), { cost: 1n });
	const rooted = origin.scope(Path.from("a/b/c"), Path.Prefixes.parse([""]));
	const { next, ok, close } = routedAnswer(rooted, undefined, Path.from("d"));
	try {
		await ok();
		const msgs: AnnounceBroadcast[] = [];
		for (;;) {
			const msg = await next();
			msgs.push(msg);
			if (msg.status === "synced") break;
		}
		const starts = msgs.flatMap((msg) => (msg.status === "start" ? [msg] : []));
		expect(starts.map((msg) => `${msg.suffix} above ${msg.claim.above}`)).toEqual(["d above 1"]);
		expect(starts.map((msg) => msg.identity)).toEqual([narrow.identity]);

		const request = origin.consume().request(Path.from("a/b/c/d/x"));
		expect(await askedFirst(Path.from("a/b/c/d/x"), [narrow, broad])).toBe(narrow);
		request.close();

		// Both filings land at "d". Withdrawing the winner uncovers the unchanged ancestor.
		narrow.withdraw();
		expect(await next()).toMatchObject({ status: "start", suffix: "d", identity: broad.identity });
		expect(await next()).toEqual({ status: "endedId", id: 0n, lost: false });
		narrow.announce();
		expect(await next()).toMatchObject({ status: "start", suffix: "d", identity: narrow.identity });
		expect(await next()).toEqual({ status: "endedId", id: 1n, lost: true });
	} finally {
		narrow.close();
		broad.close();
		close();
		origin.close();
	}
});

// A claim is shown only where the grant, the claim's scope, and the answering handle's scope share
// a path. Beneath a handle scoped to `a/q/x`, an unscoped claim at `a` serves nothing `a/q/y`
// grants; and of two claims at `a`, the cheaper scoped to `a/q/x` gives way to the one scoped to
// `a/q/y`, shown at the granted prefix.
test("a lite-07 claim is shown only where the handle and the grant share a path", async () => {
	const prefixes = (prefix: string) => Path.Prefixes.parse([prefix]);
	const grant = new Signal<Grant | undefined>({ publish: prefixes("a/q/y"), subscribe: new Path.Prefixes() });
	const synced = async (next: () => Promise<AnnounceBroadcast>) => {
		const msgs: AnnounceBroadcast[] = [];
		for (;;) {
			const msg = await next();
			msgs.push(msg);
			if (msg.status === "synced") return msgs.flatMap((msg) => (msg.status === "start" ? [msg] : []));
		}
	};

	const origin = new OriginProducer();
	const claim = origin.claim(Path.from("a"));
	const handle = routedAnswer(origin.scope(Path.empty(), prefixes("a/q/x")), grant);
	try {
		await handle.ok();
		expect(await synced(handle.next)).toEqual([]);
	} finally {
		claim.close();
		handle.close();
		origin.close();
	}

	const both = new OriginProducer();
	const cheap = both.scope(Path.empty(), prefixes("a/q/x")).claim(Path.from("a"), { cost: 1n });
	const dear = both.scope(Path.empty(), prefixes("a/q/y")).claim(Path.from("a"), { cost: 5n });
	const answer = routedAnswer(both, grant);
	try {
		await answer.ok();
		const starts = await synced(answer.next);
		expect(starts.map((msg) => (msg.status === "start" ? [msg.suffix, msg.claim.cost] : []))).toEqual([
			[Path.from("a/q/y"), 5n],
		]);
	} finally {
		cheap.close();
		dear.close();
		answer.close();
		both.close();
	}
});

// A claim whose route is withdrawn ends, not lost, though another path still advertises the same
// named identity: only the advertisement the claim came from proves it moved.
test("a lite-07 withdrawn claim ends though its identity lives on elsewhere", async () => {
	const origin = new OriginProducer();
	const identity = { id: Identity.random(), epoch: 0n };
	const a = origin.route(Path.from("a"), { identity });
	const b = origin.route(Path.from("b"), { identity });
	const { next, ok, close } = routedAnswer(origin);
	try {
		await ok();
		for (;;) if ((await next()).status === "synced") break;
		a.withdraw();
		let msg = await next();
		while (msg.status !== "endedId") msg = await next();
		expect(msg).toEqual({ status: "endedId", id: 0n, lost: false });
	} finally {
		a.broadcast.close();
		b.broadcast.close();
		close();
		origin.close();
	}
});

// An edit swapping one prefix for another drops every claim within the one it removes, on both
// ends, and tells again what the one it adds covers, under the next Announce IDs.
test("a lite-07 swap edit tells again what the added prefix covers", async () => {
	const origin = new OriginProducer();
	const cam = publish(origin, Path.from("room/a/cam"));
	const mic = publish(origin, Path.from("room/b/mic"));
	const { next, ok, request, close } = routedAnswer(origin, undefined, Path.from("room/a"));
	const until = async () => {
		const msgs: AnnounceBroadcast[] = [];
		for (;;) {
			const msg = await next();
			msgs.push(msg);
			if (msg.status === "synced") return msgs;
		}
	};
	try {
		await ok();
		expect(await until()).toMatchObject([
			{ status: "start", suffix: "room/a/cam" },
			{ status: "synced", prefix: 0n },
		]);

		request([0n], [Path.from("room")]);
		await ok();
		expect(await until()).toMatchObject([
			{ status: "start", suffix: "room/a/cam" },
			{ status: "start", suffix: "room/b/mic" },
			{ status: "synced", prefix: 1n },
		]);

		request([1n], [Path.from("room/a")]);
		await ok();
		expect(await until()).toMatchObject([
			{ status: "start", suffix: "room/a/cam" },
			{ status: "synced", prefix: 2n },
		]);
		// The claim told last holds the fourth Announce ID.
		cam.close();
		expect(await next()).toEqual({ status: "endedId", id: 3n, lost: false });
	} finally {
		cam.close();
		mic.close();
		close();
		origin.close();
	}
});

// Each edit the peer may not send is a violation, which the session closes on.
test("a lite-07 edit the peer may not send is a violation", async () => {
	const origin = new OriginProducer();
	const answers: ReturnType<typeof routedAnswer>[] = [];
	const answer = async (prefix: string) => {
		const made = routedAnswer(origin, undefined, Path.from(prefix));
		answers.push(made);
		await made.ok();
		expect(await made.next()).toEqual({ status: "synced", prefix: 0n });
		return made;
	};
	try {
		// A Prefix ID never assigned, and one removed twice.
		const unknown = await answer("a");
		expect(() => unknown.request([1n], [])).toThrow(ProtocolViolation);
		expect(() => unknown.request([0n, 0n], [])).toThrow(ProtocolViolation);
		// A prefix at or below another in the set the edit leaves, in either order.
		const nested = await answer("a");
		expect(() => nested.request([], [Path.from("a/b")])).toThrow(ProtocolViolation);
		expect(() => nested.request([], [Path.empty()])).toThrow(ProtocolViolation);
		expect(() => nested.request([], [Path.from("a")])).toThrow(ProtocolViolation);
		expect(() => nested.request([], [Path.from("b"), Path.from("b/c")])).toThrow(ProtocolViolation);
		// Removed and added again in one edit is no nesting.
		nested.request([0n], [Path.from("a")]);
		await nested.ok();
		expect(await nested.next()).toEqual({ status: "synced", prefix: 1n });
		// A second edit before the first is answered, whole or the first part of one: a peer
		// that never reads its answers leaves one edit here.
		const early = await answer("a");
		early.request([], [Path.from("b")]);
		expect(() => early.request([], [Path.from("c")])).toThrow(ProtocolViolation);
		expect(() => early.publisher.request(true, [], [])).toThrow(ProtocolViolation);
		await early.ok();
		expect(await early.next()).toEqual({ status: "synced", prefix: 1n });
		early.request([1n], [Path.from("c")]);
		await early.ok();
		expect(await early.next()).toEqual({ status: "synced", prefix: 2n });
		// A set past what one message holds.
		const large = await answer("a");
		const long = (i: number) => Path.from(`${String(i).padStart(4, "0")}/${"x".repeat(1000)}`);
		expect(() =>
			large.request(
				[],
				Array.from({ length: 66 }, (_, i) => long(i)),
			),
		).toThrow(ProtocolViolation);
	} finally {
		for (const made of answers) made.close();
		origin.close();
	}
});

// A claim our grant no longer lets us publish is lost to the peer, since its publisher never
// ended it, and is told again once the grant covers it.
test("a lite-07 grant change loses and tells again the claims it moves", async () => {
	const origin = new OriginProducer();
	const cam = publish(origin, Path.from("a/x"));
	const grant = new Signal<Grant | undefined>(grantOf("a/x"));
	const { next, ok, close } = routedAnswer(origin, grant);
	try {
		await ok();
		expect(await next()).toMatchObject({ status: "start", suffix: "a/x" });
		expect(await next()).toEqual({ status: "synced", prefix: 0n });

		grant.set(grantOf("b"));
		expect(await next()).toEqual({ status: "endedId", id: 0n, lost: true });
		grant.set(grantOf("a/x"));
		expect(await next()).toMatchObject({ status: "start", suffix: "a/x" });
	} finally {
		cam.close();
		close();
		origin.close();
	}
});

// A claim covering more than was asked for is presented at the requested prefix, that many
// segments above it.
test("a lite-07 claim above the requested prefix is presented at it", async () => {
	const origin = new OriginProducer();
	const room = publish(origin, Path.from("room"));
	const prefix = Path.from("room/a/b");
	const { next, ok, close } = routedAnswer(origin, undefined, prefix);
	try {
		await ok();
		expect(await next()).toMatchObject({ status: "start", suffix: prefix, claim: ownClaim(0n, 2n) });
		expect(await next()).toEqual({ status: "synced", prefix: 0n });
	} finally {
		room.close();
		close();
		origin.close();
	}
});

// The publishing origin closing ends its claims. The stream stays: only this side leaving the
// session finishes it.
test("a lite-07 answer ends its claims once the publishing origin closes", async () => {
	const origin = new OriginProducer();
	const cam = publish(origin, Path.from("cam"));
	const { next, ok, close } = routedAnswer(origin);
	try {
		await ok();
		expect(await next()).toMatchObject({ status: "start", suffix: "cam" });
		expect(await next()).toEqual({ status: "synced", prefix: 0n });

		origin.close();
		expect(await next()).toEqual({ status: "endedId", id: 0n, lost: false });
	} finally {
		cam.close();
		close();
	}
});

// Leaving the session finishes the Announce Stream, which ends everything the peer was sent and
// is how it learns this side is going.
test("a lite-07 answer finishes the stream as the session leaves", async () => {
	const origin = new OriginProducer();
	const cam = publish(origin, Path.from("cam"));
	const { publisher, next, ok, finished, close } = routedAnswer(origin);
	try {
		await ok();
		expect(await next()).toMatchObject({ status: "start", suffix: "cam" });
		expect(await next()).toEqual({ status: "synced", prefix: 0n });

		const drained = publisher.drain();
		expect(await finished()).toBe(true);
		await drained;
	} finally {
		cam.close();
		close();
		origin.close();
	}
});

// A request names the forwarding node that should serve it, or none. An endpoint forwards
// nothing, so it serves the request itself whichever the request names.
test("a lite-07 request naming a node is served here", async () => {
	const version = Version.DRAFT_07;
	const named = await Writer.collect(version, async (w) => {
		await w.u53(3);
		await w.string("cam");
		// No identity pinned, then Node ID 7, marked: a node's marked identity.
		await w.u53(0);
		await w.bool(false);
		await w.u62(7n);
		await w.bool(true);
		await w.string("video");
	});
	// The message's own size prefix, then its body.
	const sized = await Writer.collect(version, async (w) => {
		await w.u53(named.byteLength - 1);
		await w.write(named.subarray(1));
	});
	const msg = await TrackMessage.decode(new Reader(undefined, sized, version), version);
	expect(msg).toMatchObject({ broadcast: "cam", track: "video", identity: undefined });
});

// Lite-07: Position matches exact group (including 0), never falling back to an earlier group's
// span; a Position End frame slice closes the Group Stream with bare FIN (no GROUP_END) and the
// Subscribe Stream cleanly on SUBSCRIBE + FIN, whether the FIN shares the SUBSCRIBE's packet or
// follows it, and a Position past the live edge waits for its group. Mirrors the Rust
// `position_zero_and_exact_group_match`.
test("lite-07 bounded SUBSCRIBE Position matches exact group and closes frame slice without GROUP_END", async () => {
	const version = Version.DRAFT_07;
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const route = origin.route(Path.from("room"));
	const track = defined(route.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const g0 = hooks.createEmpty(track, 0n);
	for (let i = 0; i < 4; i++) {
		g0.writeFrame({ payload: new TextEncoder().encode(`f${i}`), timestamp: Timestamp.fromMillis(i * 100) });
	}
	g0.finishAt(1000n);
	// Appended, so the keys between it and group 0 were never produced.
	const g1 = track.appendGroup(textFrame("g1", Timestamp.fromMillis(1000)));
	g1.finishAt(2000n);

	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const serveBidi = (async () => {
		const reader = pair.server.incomingBidirectionalStreams.getReader();
		try {
			for (;;) {
				const next = await reader.read();
				if (next.done) break;
				const s = new Stream({ readable: next.value.readable, writable: next.value.writable, version });
				const typ = await s.reader.u53();
				if (typ === 2) {
					const sub = await Subscribe.decode(s.reader, version);
					void publisher.runSubscribe(sub, s);
				}
			}
		} catch {}
	})();

	const uniReader = pair.client.incomingUnidirectionalStreams.getReader();
	const readGroup = async () => {
		const next = await uniReader.read();
		if (next.done) throw new Error("expected group stream");
		const r = new Reader(next.value, undefined, version);
		expect(await r.u53()).toBe(0);
		const header = await GroupMessage.decode(r, version);
		const frames: string[] = [];
		let sawGroupEnd = false;
		while (!(await r.done())) {
			const encodedLen = await r.u53();
			if (encodedLen === 0) {
				// GROUP_END: 0 followed by end-delta varint.
				sawGroupEnd = true;
				await r.u62();
				break;
			}
			const payloadLen = encodedLen - 1;
			// The timestamp delta, which frame 0 omits.
			if (header.frameStart !== 0 || frames.length > 0) await r.varint();
			const payload = await r.read(payloadLen);
			frames.push(new TextDecoder().decode(payload));
		}
		return { header, frames, sawGroupEnd };
	};

	const oneShot = async (
		id: bigint,
		start: { absolute: bigint; frame: number } | { time: bigint },
		end: { absolute: bigint; frame: number } | { time: bigint },
		delayed = false,
		more: { start: { time: bigint }; end: { time: bigint } }[] = [],
	) => {
		const s = await Stream.open(pair.client, { version });
		const msg = new Subscribe({
			id,
			broadcast: Path.from("room"),
			track: "video",
			priority: 0,
			order: "ascending",
			maxDelay: null,
			ranges: [{ start, end }, ...more],
		});
		const bytes = await Writer.collect(version, async (w) => {
			await w.u53(2);
			await msg.encode(w, version);
		});
		// The write may yield to the budget first, so close only once the transport took it.
		await s.writer.write(bytes);
		// A delayed FIN lands once the publisher is already serving the SUBSCRIBE.
		if (delayed) for (let i = 0; i < 5; i++) await yieldNow();
		s.writer.close();
		const responses = [];
		for (;;) {
			const resp = await decodeSubscribeResponseMaybe(s.reader, version);
			if (!resp) break;
			responses.push(resp);
		}
		return responses;
	};

	try {
		// 1) Whole group 0: [Position(0, 0), Position(1, 0)) delivers all 4 frames + GROUP_END + clean FIN.
		const wholeGroup = readGroup();
		const wholeResponses = await oneShot(0n, { absolute: 0n, frame: 0 }, { absolute: 1n, frame: 0 });
		const whole = await wholeGroup;
		expect(whole.header.key).toBe(0n);
		expect(whole.frames).toEqual(["f0", "f1", "f2", "f3"]);
		expect(whole.sawGroupEnd).toBe(true);
		expect(wholeResponses.some((r) => "start" in r && r.start.start === 0n)).toBe(true);
		expect(wholeResponses.some((r) => given(r) !== undefined)).toBe(false);

		// 2) Exact Position(500, 0) inside group 0's span [0, 1000) must NOT fall back to group 0.
		const missResponses = await oneShot(1n, { absolute: 500n, frame: 0 }, { absolute: 501n, frame: 0 });
		// No group starts there: a key inside a whole group's span is skipped.
		expect(missResponses.some((r) => "skip" in r)).toBe(true);
		// So is one there partway through, or at the span's first inner start: the skip names the
		// starts asked, whatever frame the Position names. Mirrors the Rust
		// `lite07_a_bounded_position_inside_a_span_settles_live`.
		for (const [id, at, frame] of [
			[8n, 500n, 2],
			[9n, 1n, 0],
		] as const) {
			const inside = await oneShot(id, { absolute: at, frame }, { absolute: 501n, frame: 0 });
			expect(inside.map(given).filter((hole) => hole !== undefined)).toEqual([["skip", at, 501n]]);
		}

		// 3) Frame slice [Position(0, 1), Position(0, 3)) delivers f1, f2 and closes with bare FIN (NO GROUP_END).
		const sliceGroup = readGroup();
		const sliceResponses = await oneShot(2n, { absolute: 0n, frame: 1 }, { absolute: 0n, frame: 3 });
		const slice = await sliceGroup;
		expect(slice.header.key).toBe(0n);
		expect(slice.header.frameStart).toBe(1);
		expect(slice.frames).toEqual(["f1", "f2"]);
		expect(slice.sawGroupEnd).toBe(false);
		expect(sliceResponses.some((r) => "start" in r && r.start.start === 0n)).toBe(true);
		expect(sliceResponses.some((r) => given(r) !== undefined)).toBe(false);

		// 3b) Group finished at exact Position End [Position(0, 0), Position(0, 4)) STILL emits GROUP_END + FIN.
		const exactEndGroup = readGroup();
		const exactEndResponses = await oneShot(4n, { absolute: 0n, frame: 0 }, { absolute: 0n, frame: 4 });
		const exactEnd = await exactEndGroup;
		expect(exactEnd.header.key).toBe(0n);
		expect(exactEnd.frames).toEqual(["f0", "f1", "f2", "f3"]);
		expect(exactEnd.sawGroupEnd).toBe(true);
		expect(exactEndResponses.some((r) => "start" in r && r.start.start === 0n)).toBe(true);
		expect(exactEndResponses.some((r) => given(r) !== undefined)).toBe(false);

		// 4) A FIN arriving after the SUBSCRIBE, as when the write and close land in separate STREAM
		// frames, gets the same responses as one in the SUBSCRIBE's packet.
		const sameGroup = readGroup();
		const same = await oneShot(5n, { absolute: 1000n, frame: 0 }, { absolute: 1001n, frame: 0 });
		expect((await sameGroup).frames).toEqual(["g1"]);
		const lateGroup = readGroup();
		const late = await oneShot(6n, { absolute: 1000n, frame: 0 }, { absolute: 1001n, frame: 0 }, true);
		expect((await lateGroup).frames).toEqual(["g1"]);
		expect(late).toEqual(same);

		// 5) A Position past the live edge waits for its group, served once written live.
		const pastGroup = readGroup();
		const past = oneShot(7n, { absolute: 2000n, frame: 0 }, { absolute: 2001n, frame: 0 }, true);
		for (let i = 0; i < 5; i++) await yieldNow();
		const g2 = track.appendGroup(textFrame("live", Timestamp.fromMillis(2000)));
		g2.finishAt(3000n);
		const live = await pastGroup;
		expect(live.header.key).toBe(2000n);
		expect(live.frames).toEqual(["live"]);
		expect(live.sawGroupEnd).toBe(true);
		const pastResponses = await past;
		expect(pastResponses.some((r) => "start" in r && r.start.start === 2000n)).toBe(true);
		expect(pastResponses.some((r) => given(r) !== undefined)).toBe(false);

		// 6) With a fill handler open, the track's own publisher asks it for a Position past the
		// live edge at once rather than wait. Mirrors the Rust `TrackState::fills_fetches`.
		const requests = track.requests();
		const asked: bigint[] = [];
		const servingFill = (async () => {
			const fill = await requests.requestedFill();
			if (!fill) throw new Error("expected a fill for group 3000");
			asked.push(fill.start);
			expect(fill.start).toBe(3000n);
			expect(fill.end).toBe(3001n);
			const group = fill.accept(3000n);
			if (group) {
				group.writeFrame({
					payload: new TextEncoder().encode("filled"),
					timestamp: Timestamp.fromMillis(3000),
				});
				group.finishAt(4000n);
			}
			fill.close();
		})();
		try {
			const filledGroup = readGroup();
			const filledResponses = await oneShot(
				8n,
				{ absolute: 3000n, frame: 0 },
				{ absolute: 3001n, frame: 0 },
				true,
			);
			const filled = await filledGroup;
			expect(filled.header.key).toBe(3000n);
			expect(filled.frames).toEqual(["filled"]);
			expect(filledResponses.some((r) => "start" in r && r.start.start === 3000n)).toBe(true);
			await servingFill;

			// 7) A bounded range from a time names no group, so it is no fetch: past the live edge it
			// waits for live production even with the fill handler open, as in Rust.
			const timedGroup = readGroup();
			const timed = oneShot(9n, { time: 5000n }, { time: 5000n }, true);
			const stray = requests.requestedFill().then((fill) => {
				if (fill) asked.push(fill.start);
				fill?.close();
			});
			for (let i = 0; i < 5; i++) await yieldNow();
			const g5 = track.appendGroup(textFrame("timed", Timestamp.fromMillis(5000)));
			g5.finishAt(6000n);
			expect((await timedGroup).frames).toEqual(["timed"]);
			await timed;
			// The time start's own lookup may ask for a group below it; nothing asks for the group itself.
			expect(asked).not.toContain(5000n);
			requests.close();
			await stray;
		} finally {
			requests.close();
		}

		const more = track.requests();
		const askedMore: bigint[] = [];
		const servingMore = (async () => {
			for (let fill = await more.requestedFill(); fill; fill = await more.requestedFill()) {
				askedMore.push(fill.start);
				if (fill.start === 8000n) {
					const group = fill.accept(8000n);
					group?.writeFrame({
						payload: new TextEncoder().encode("filled8"),
						timestamp: Timestamp.fromMillis(8000),
					});
					group?.finishAt(9000n);
				}
				fill.close();
			}
		})();
		try {
			// 8) An empty range beside a Position leaves the request a fetch, which the handler answers.
			const emptyGroup = readGroup();
			await oneShot(10n, { absolute: 8000n, frame: 0 }, { absolute: 8001n, frame: 0 }, true, [
				{ start: { time: 3000n }, end: { time: 2000n } },
			]);
			expect((await emptyGroup).frames).toEqual(["filled8"]);

			// 9) A time start pinned to the group it resolved to by a priority-only update is still no
			// fetch: a group past the live edge waits for live production.
			const s = await Stream.open(pair.client, { version });
			const msg = new Subscribe({
				id: 11n,
				broadcast: Path.from("room"),
				track: "video",
				priority: 0,
				order: "ascending",
				maxDelay: null,
				ranges: [{ start: { time: 8000n }, end: { absolute: 10500n, frame: 0 } }],
			});
			await s.writer.write(
				await Writer.collect(version, async (w) => {
					await w.u53(2);
					await msg.encode(w, version);
				}),
			);
			expect((await readGroup()).header.key).toBe(8000n);
			await new SubscribeUpdate({ priority: 1, ranges: [] }).encode(s.writer, version);
			for (let i = 0; i < 5; i++) await yieldNow();
			const pinnedGroup = readGroup();
			// Nothing asked for the groups past the edge before one is written.
			expect(askedMore).toEqual([8000n]);
			const g10 = track.appendGroup(textFrame("live10", Timestamp.fromMillis(10000)));
			g10.finishAt(10500n);
			const pinned = await pinnedGroup;
			expect(pinned.header.key).toBe(10000n);
			expect(pinned.frames).toEqual(["live10"]);
			s.writer.close();
			while (await decodeSubscribeResponseMaybe(s.reader, version)) {}
		} finally {
			more.close();
			await servingMore;
		}
	} finally {
		pair.client.close();
		pair.server.close();
		await serveBidi;
		publisher.close();
		route.broadcast.close();
		origin.close();
	}
});

test("lite-07 bounded Position inside a lone or open whole span settles live", async () => {
	const version = Version.DRAFT_07;
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const route = origin.route(Path.from("room"));
	const track = defined(route.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	// Only group 0 exists, finished at 1000: no successor group is appended.
	const g0 = hooks.createEmpty(track, 0n);
	g0.writeFrame(textFrame("f0", Timestamp.fromMillis(0)));
	g0.writeFrame(textFrame("f1", Timestamp.fromMillis(50)));
	g0.finishAt(1000n);

	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const serveBidi = (async () => {
		const reader = pair.server.incomingBidirectionalStreams.getReader();
		try {
			for (;;) {
				const next = await reader.read();
				if (next.done) break;
				const s = new Stream({ readable: next.value.readable, writable: next.value.writable, version });
				const typ = await s.reader.u53();
				if (typ === 2) {
					const sub = await Subscribe.decode(s.reader, version);
					void publisher.runSubscribe(sub, s);
				}
			}
		} catch {}
	})();

	const uniReader = pair.client.incomingUnidirectionalStreams.getReader();

	const oneShot = async (
		id: bigint,
		ranges: {
			start: { absolute: bigint; frame: number };
			end: { absolute: bigint; frame: number };
		}[],
	) => {
		const s = await Stream.open(pair.client, { version });
		const msg = new Subscribe({
			id,
			broadcast: Path.from("room"),
			track: "video",
			priority: 0,
			order: "ascending",
			maxDelay: null,
			ranges,
		});
		const bytes = await Writer.collect(version, async (w) => {
			await w.u53(2);
			await msg.encode(w, version);
		});
		await s.writer.write(bytes);
		s.writer.close();
		const responses = [];
		for (;;) {
			const resp = await decodeSubscribeResponseMaybe(s.reader, version);
			if (!resp) break;
			responses.push(resp);
		}
		return responses;
	};

	try {
		// 1) Lone finished group [0, 1000) with no successor: Position(500, 0)..Position(501, 0) settles live.
		const lone = await oneShot(0n, [{ start: { absolute: 500n, frame: 0 }, end: { absolute: 501n, frame: 0 } }]);
		expect(lone.map(given).filter((hole) => hole !== undefined)).toEqual([["skip", 500n, 501n]]);

		// 2) Frame-limited slice on group 0 sends bare FIN (no GROUP_END), so inner 500..501 is still skipped.
		const sliceStream = uniReader.read();
		const sliced = await oneShot(1n, [
			{ start: { absolute: 0n, frame: 0 }, end: { absolute: 0n, frame: 1 } },
			{ start: { absolute: 500n, frame: 0 }, end: { absolute: 501n, frame: 0 } },
		]);
		expect(sliced.map(given).filter((hole) => hole !== undefined)).toEqual([["skip", 500n, 501n]]);
		expect((await sliceStream).done).toBe(false);

		// 3) Open group 1000 parks the inner Position request until finishAt(2000n) wakes and closes it.
		const g1000 = track.appendGroup(textFrame("g1", Timestamp.fromMillis(1000)));
		let settled = false;
		const pending = oneShot(2n, [
			{ start: { absolute: 1100n, frame: 0 }, end: { absolute: 1200n, frame: 0 } },
		]).then((responses) => {
			settled = true;
			return responses;
		});
		for (let i = 0; i < 5; i++) await yieldNow();
		expect(settled).toBe(false);
		g1000.finishAt(2000n);
		const woken = await pending;
		expect(woken.map(given).filter((hole) => hole !== undefined)).toEqual([["skip", 1100n, 1200n]]);
	} finally {
		pair.client.close();
		pair.server.close();
		await serveBidi;
		publisher.close();
		route.broadcast.close();
		origin.close();
	}
});

test("lite-07 origin with no fill handler finds a fetched group it skipped not found", async () => {
	// Mirrors the Rust `remove_fetch::an_origin_fetch_of_a_skipped_group_is_not_found`: a FETCH of
	// the group is not found, so a bounded SUBSCRIBE of it is too, rather than wait on a group the
	// producer moved past.
	const version = Version.DRAFT_07;
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const route = origin.route(Path.from("room"));
	const track = defined(route.broadcast.createTrack("value", { maxAge: null }));
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const serveBidi = (async () => {
		const reader = pair.server.incomingBidirectionalStreams.getReader();
		try {
			for (;;) {
				const next = await reader.read();
				if (next.done) break;
				const s = new Stream({ readable: next.value.readable, writable: next.value.writable, version });
				if ((await s.reader.u53()) === 2)
					void publisher.runSubscribe(await Subscribe.decode(s.reader, version), s);
			}
		} catch {}
	})();
	// The keys of the group streams that arrive.
	const served: bigint[] = [];
	const serveUni = (async () => {
		const reader = pair.client.incomingUnidirectionalStreams.getReader();
		try {
			for (let next = await reader.read(); !next.done; next = await reader.read()) {
				const r = new Reader(next.value, undefined, version);
				await r.u53();
				served.push((await GroupMessage.decode(r, version)).key);
			}
		} catch {}
	})();
	// A one-shot bounded SUBSCRIBE of group `key`, from its frame 1, once sent: its responses resolve
	// once its stream ends.
	const fetch = async (id: bigint, key: bigint) => {
		const s = await Stream.open(pair.client, { version });
		const msg = new Subscribe({
			id,
			broadcast: Path.from("room"),
			track: "value",
			priority: 0,
			order: "ascending",
			maxDelay: null,
			ranges: [{ start: { absolute: key, frame: 1 }, end: { absolute: key + 1n, frame: 0 } }],
		});
		await s.writer.write(
			await Writer.collect(version, async (w) => {
				await w.u53(2);
				await msg.encode(w, version);
			}),
		);
		s.writer.close();
		const responses = (async () => {
			const responses = [];
			for (let resp = await decodeSubscribeResponseMaybe(s.reader, version); resp; ) {
				responses.push(resp);
				resp = await decodeSubscribeResponseMaybe(s.reader, version);
			}
			return responses;
		})();
		return { responses };
	};
	// Created, not appended, so the keys below stay unskipped for the fill in step 2.
	const write = (key: bigint) => {
		const group = hooks.createGroup(track, textFrame(`${key}`, Timestamp.unscaled(key)));
		group.writeFrame({ payload: new TextEncoder().encode(`${key}b`), timestamp: Timestamp.unscaled(key) });
		group.finish();
	};
	try {
		// 1) Asked before any group exists, group 3 may still be written, so it waits until group 4 is.
		const skipped = await fetch(0n, 3n);
		for (let i = 0; i < 5; i++) await yieldNow();
		write(4n);
		const drop = (await skipped.responses).find((resp) => "drop" in resp);
		expect(drop && "drop" in drop ? [drop.drop.start, drop.drop.end] : undefined).toEqual([3n, 4n]);

		// 2) A fill asked and still unanswered when the last handler closes brings its group to a later
		// fetch too.
		const requests = track.requests();
		const first = await fetch(1n, 2n);
		const fill = defined(await requests.requestedFill());
		requests.close();
		const second = await fetch(2n, 2n);
		for (let i = 0; i < 5; i++) await yieldNow();
		const filling = defined(fill.accept(2n));
		filling.writeFrame({ payload: new TextEncoder().encode("2"), timestamp: Timestamp.unscaled(2n) });
		filling.writeFrame({ payload: new TextEncoder().encode("2b"), timestamp: Timestamp.unscaled(2n) });
		filling.finish();
		fill.close();
		for (const responses of [await first.responses, await second.responses]) {
			expect(responses.some((resp) => "drop" in resp)).toBe(false);
		}
		// A group stream is independent of its subscribe stream, so it can still be in flight once the
		// responses end.
		await settle();
		expect(served.filter((key) => key === 2n)).toEqual([2n, 2n]);
	} finally {
		pair.client.close();
		pair.server.close();
		await serveBidi;
		await serveUni;
		publisher.close();
		route.broadcast.close();
		origin.close();
	}
});

test("lite-07 origin counts a fetch of the history it holds as no demand", async () => {
	// Mirrors the Rust `Preferences::register`: a fetch of what the track already holds reads the cache
	// alone, so a publisher gating work on `Demand.wanted`, such as an idle encoder, never sees it. One
	// past the newest group waits for live production, which it then asks for.
	const version = Version.DRAFT_07;
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const route = origin.route(Path.from("room"));
	const track = defined(route.broadcast.createTrack("value", { maxAge: null }));
	const write = (key: bigint) => {
		const group = track.appendGroup(textFrame(`${key}`, Timestamp.unscaled(key)));
		group.finish();
	};
	write(0n);
	write(1n);
	const wanted: boolean[] = [];
	const watching = track.demand().wanted.subscribe((value) => wanted.push(value));
	const live: boolean[] = [];
	const watchingLive = track.subscription.subscribe((value) => live.push(value !== undefined));
	// The wire's aggregate, which a requested track's handler reads, leaves those fetches out too.
	const requested: boolean[] = [];
	const watchingRequested = hooks.requested(track).subscribe((value) => requested.push(value !== undefined));
	const publisher = new Publisher(pair.server, version, randomHop(), origin.consume());
	const serveBidi = (async () => {
		const reader = pair.server.incomingBidirectionalStreams.getReader();
		try {
			for (;;) {
				const next = await reader.read();
				if (next.done) break;
				const s = new Stream({ readable: next.value.readable, writable: next.value.writable, version });
				if ((await s.reader.u53()) === 2)
					void publisher.runSubscribe(await Subscribe.decode(s.reader, version), s);
			}
		} catch {}
	})();
	// The keys of the group streams that arrive.
	const served: bigint[] = [];
	const serveUni = (async () => {
		const reader = pair.client.incomingUnidirectionalStreams.getReader();
		try {
			for (let next = await reader.read(); !next.done; next = await reader.read()) {
				const r = new Reader(next.value, undefined, version);
				await r.u53();
				served.push((await GroupMessage.decode(r, version)).key);
			}
		} catch {}
	})();
	// A bounded SUBSCRIBE + FIN of group `key`, whose responses resolve once its stream ends, sending
	// `updates` before the FIN.
	const fetch = async (id: bigint, key: bigint, updates: SubscribeUpdate[] = []) => {
		const s = await Stream.open(pair.client, { version });
		const msg = new Subscribe({
			id,
			broadcast: Path.from("room"),
			track: "value",
			priority: 0,
			order: "ascending",
			maxDelay: null,
			ranges: [{ start: { absolute: key, frame: 0 }, end: { absolute: key + 1n, frame: 0 } }],
		});
		await s.writer.write(
			await Writer.collect(version, async (w) => {
				await w.u53(2);
				await msg.encode(w, version);
			}),
		);
		for (const update of updates) {
			await update.encode(s.writer, version);
			for (let i = 0; i < 5; i++) await yieldNow();
		}
		s.writer.close();
		const responses = [];
		for (let resp = await decodeSubscribeResponseMaybe(s.reader, version); resp; ) {
			responses.push(resp);
			resp = await decodeSubscribeResponseMaybe(s.reader, version);
		}
		return responses;
	};
	try {
		// 1) Group 0, and group 1, the newest, held whole: served from the cache, never demand, nor
		// once an update editing no range comes before the FIN.
		const unedited = new SubscribeUpdate({ priority: 0, ranges: [] });
		for (const [id, key, updates] of [
			[0n, 0n, []],
			[1n, 1n, [unedited]],
		] as const) {
			expect((await fetch(id, key, [...updates])).some((resp) => "drop" in resp)).toBe(false);
		}
		for (let i = 0; i < 5; i++) await yieldNow();
		expect(served).toEqual([0n, 1n]);
		expect(wanted).not.toContain(true);
		expect(live).not.toContain(true);
		expect(requested).not.toContain(true);

		// 2) Group 2, past the newest, waits for live production, and asks for it.
		const past = fetch(2n, 2n);
		for (let i = 0; i < 5; i++) await yieldNow();
		expect(track.demand().wanted.peek()).toBe(true);
		expect(hooks.requested(track).peek()).toBeDefined();
		write(2n);
		expect((await past).some((resp) => "drop" in resp)).toBe(false);
		// The group stream can still be in flight once its subscribe stream ends.
		await settle();
		expect(served).toEqual([0n, 1n, 2n]);
	} finally {
		watching();
		watchingLive();
		watchingRequested();
		pair.client.close();
		pair.server.close();
		await serveBidi;
		await serveUni;
		publisher.close();
		route.broadcast.close();
		origin.close();
	}
});

for (const update of [false, true]) {
	test(`lite-07: a bounded pause keeps its floor beside a live range on ${update ? "update" : "subscribe"}`, async () => {
		const pause = { start: { time: 1500n }, end: { time: 1500n } };
		const live = { start: { time: 2000n } };
		const version = Version.DRAFT_07;
		const sub = await servedSubscription({
			version,
			maxAge: Duration.millis(3_600_000),
			ranges: update ? [live] : [live, pause],
		});
		try {
			for (const [key, end] of [
				[1000, 1200],
				[1700, 2000],
				[2000, 2100],
			] as const) {
				const group = hooks.appendEmpty(sub.track, Timestamp.fromMillis(key));
				group.writeFrame(textFrame("x", Timestamp.fromMillis(key)));
				group.finishAt(BigInt(end));
			}
			expect(await sub.servedSequence()).toBe(2000n);
			const local = sub.track.subscribe({ ranges: [{ start: 1500n, end: 1500n }] }).ordered();
			try {
				expect(await local.nextGroup()).toBeUndefined();
				expect(local.floor()).toBe(1200n);
			} finally {
				local.close();
			}
			if (update) await replayUpdate({ priority: 0, ranges: [pause] }).encode(sub.client.writer, version);
			for (;;) {
				const response = await decodeSubscribeResponse(sub.client.reader, version);
				if ("start" in response && response.start.id === 1n) {
					expect(response.start.start).toBe(1200n);
					break;
				}
			}
			expect(await holesToFinish(sub.client.reader, 1)).toEqual([["skip", 1200n, 1501n]]);
		} finally {
			await sub.close();
		}
	});
}

test("lite-07: a bounded update before the oldest group settles its gaps below live delivery", async () => {
	const version = Version.DRAFT_07;
	const sub = await servedSubscription({
		version,
		prefill: [1000n, 2000n],
		maxAge: Duration.millis(3_600_000),
		ranges: [{ start: { time: 2000n } }],
	});
	try {
		expect(await sub.servedSequence()).toBe(2000n);
		await replayUpdate({ priority: 0, ranges: [{ start: { time: 500n }, end: { time: 1500n } }] }).encode(
			sub.client.writer,
			version,
		);
		for (;;) {
			const response = await decodeSubscribeResponse(sub.client.reader, version);
			if ("start" in response && response.start.id === 1n) {
				expect(response.start.start).toBe(500n);
				break;
			}
		}
		expect(await sub.servedSequence()).toBe(1000n);
		sub.track.finish();
		sub.track.close();
		expect(await holesToFinish(sub.client.reader)).toEqual([
			["drop", 500n, 1000n],
			["drop", 1001n, 1501n],
		]);
	} finally {
		await sub.close();
	}
});
