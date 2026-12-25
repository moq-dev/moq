import { expect, jest, onTestFinished, test } from "bun:test";
import { Duration, now } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { useManualClock } from "../clock.test-util.ts";
import * as Connection from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { StreamCode } from "../error.ts";
import { hooks } from "../internal.ts";
import { GRACE } from "../ledger.ts";
import { createMockTransportPair, settlesWithin, textFrame } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { withMax } from "../subscription.test-util.ts";
import { Tail } from "../tail.ts";
import { Timescale, Timestamp } from "../time.ts";
import * as track from "../track.ts";
import { wireOf } from "../wire.ts";
import { Fetch, FetchOk } from "./fetch.ts";
import { Join } from "./join.ts";
import {
	decodeFetchObject,
	EndOfRange,
	FetchEndOfRange,
	FetchFrame,
	type GroupFlags,
	Group as GroupMessage,
	hasGroupEnd,
} from "./object.ts";
import type { MessageLocation } from "./parameters.ts";
import { PublishDone, PublishDoneStatus } from "./publish.ts";
import { RequestError } from "./request.ts";
import { NativeSession } from "./session.ts";
import { Subscribe, SubscribeOk } from "./subscribe.ts";
import { Subscriber } from "./subscriber.ts";
import { ALPN, type IetfVersion, Version, versionName } from "./version.ts";

const manual = useManualClock();

const VERSIONS = [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const;
const VERSION = Version.DRAFT_18;
const ALPNS: Record<IetfVersion, string> = {
	[Version.DRAFT_18]: ALPN.DRAFT_18,
	[Version.DRAFT_20]: ALPN.DRAFT_20,
	[Version.DRAFT_22]: ALPN.DRAFT_22,
	[Version.DRAFT_23]: ALPN.DRAFT_23,
};
const ALIAS = 9n;
/** The group SUBSCRIBE_OK names as Largest in most cases below. */
const GROUP = 3n;

const text = (s: string) => new TextEncoder().encode(s);
const untext = (b: Uint8Array | undefined) => (b ? new TextDecoder().decode(b) : undefined);

/** Accept the next bidi stream the subscriber opens. */
async function nextStream(transport: WebTransport, version: IetfVersion = VERSION): Promise<Stream> {
	const reader =
		transport.incomingBidirectionalStreams.getReader() as ReadableStreamDefaultReader<WebTransportBidirectionalStream>;
	try {
		const next = await reader.read();
		if (next.done) throw new Error("the session ended before the subscriber opened a stream");
		return new Stream({ readable: next.value.readable, writable: next.value.writable, version });
	} finally {
		reader.releaseLock();
	}
}

/** Whether the subscriber opens a bidi stream before `clock` advances `duration`. */
async function opens(transport: WebTransport, clock: Manual, duration = Duration.millis(200)): Promise<boolean> {
	const reader = transport.incomingBidirectionalStreams.getReader();
	try {
		return await settlesWithin(reader.read(), clock, duration);
	} finally {
		reader.releaseLock();
	}
}

/** A subscriber with one track, and the SUBSCRIBE it sent, still unanswered. */
async function subscribed(version: IetfVersion = VERSION, subscription: Partial<track.Subscription> = {}) {
	const pair = createMockTransportPair(ALPNS[version]);
	const session = new NativeSession(pair.server, version, true);
	const subscriber = new Subscriber({ session });
	const consumer = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe(
			withMax({
				...track.Subscription.default(),
				delay: { max: Duration.ZERO },
				ranges: [{ start: { live: { min: Duration.ZERO, max: Duration.ZERO } } }],
				...subscription,
			}),
		);
	onTestFinished(() => {
		consumer.close();
		session.close();
	});

	const peer = await nextStream(pair.client, version);
	expect(await peer.reader.u53()).toBe(Subscribe.id);
	const subscribe = await Subscribe.decode(peer.reader, version);
	const answer = async (largest: MessageLocation | null) => {
		await peer.writer.u53(SubscribeOk.id);
		await new SubscribeOk({ trackAlias: ALIAS, largest: largest ?? undefined }).encode(peer.writer, version);
	};
	return { subscriber, consumer, subscribe, peer, answer, client: pair.client };
}

/**
 * A draft-18 subscriber with one track answered with Largest `largest`, and the joining
 * FETCH it sent in response, still unanswered.
 */
async function join(
	largest: MessageLocation | null = { groupId: GROUP, objectId: 1n },
	options: Partial<track.Subscription> = {},
) {
	const subscription = await subscribed(VERSION, options);
	await subscription.answer(largest);

	const fetching = await nextStream(subscription.client);
	expect(await fetching.reader.u53()).toBe(Fetch.id);
	const fetch = await Fetch.decode(fetching.reader, VERSION);
	return { ...subscription, fetching, fetch };
}

async function accept(fetching: Stream) {
	await fetching.writer.u53(FetchOk.id);
	await new FetchOk({ endOfTrack: false, endLocation: { group: GROUP, object: 2n } }).encode(
		fetching.writer,
		VERSION,
	);
}

async function refuse(fetching: Stream) {
	await fetching.writer.u53(RequestError.id);
	await new RequestError({ errorCode: 0x4, reasonPhrase: "not here" }).encode(fetching.writer, VERSION);
}

/** A fetch stream after its type: the header naming `requestId`, then `payloads` from object 0. */
async function head(requestId: bigint, payloads: string[], group = GROUP, version: IetfVersion = VERSION) {
	const bytes = await Writer.collect(version, async (w) => {
		await w.u62(requestId);
		for (const [object, payload] of payloads.entries()) {
			await new FetchFrame({ payload: text(payload), priority: 0 }).encode(
				w,
				{ group, object, first: object === 0 },
				version,
			);
		}
	});
	return new Reader(undefined, bytes, version);
}

function flags(firstObject: boolean): GroupFlags {
	return {
		hasExtensions: false,
		hasSubgroup: false,
		hasSubgroupObject: false,
		hasEnd: true,
		hasPriority: true,
		firstObject,
	};
}

/** A live subgroup stream for `group` starting at Object ID `start`. */
function liveStream(
	group: bigint,
	start: number,
	payloads: string[],
	version: IetfVersion = VERSION,
): [GroupMessage, Reader] {
	const bytes: number[] = [];
	for (const [i, payload] of payloads.entries()) {
		const p = text(payload);
		// Every field here is under 64, so each is a one-byte varint.
		bytes.push(i === 0 ? start : 0, p.byteLength, ...p);
	}
	const header = new GroupMessage({
		trackAlias: ALIAS,
		groupId: group,
		subGroupId: 0n,
		publisherPriority: 0,
		flags: flags(start === 0),
	});
	return [header, new Reader(undefined, new Uint8Array(bytes), version)];
}

async function frames(group: { readFrame(): Promise<{ payload: Uint8Array } | undefined> } | undefined) {
	const out: (string | undefined)[] = [];
	for (;;) {
		const frame = await group?.readFrame();
		if (!frame) return out;
		out.push(untext(frame.payload));
	}
}

test("a draft-18 join subscribes at Largest Object and fetches Largest's group", async () => {
	const { subscribe, fetch } = await join();
	expect(subscribe.filter).toEqual({ kind: "nextObject" });
	expect(subscribe.fill).toBeUndefined();
	expect(fetch.type).toEqual({ kind: "relativeJoining", subscription: subscribe.requestId, offset: 0n });
	expect(fetch.groupOrder).toBe("ascending");
	expect(fetch.requestId).not.toBe(subscribe.requestId);
});

test("an empty track sends no joining FETCH", async () => {
	using clock = manual();
	const { answer, client } = await subscribed();
	await answer(null);
	expect(await opens(client, clock)).toBe(false);
});

test("a head that lands before its tail is continued by it", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();
	await accept(fetching);

	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));
	await subscriber.handleGroup(...liveStream(GROUP, 2, ["t2", "t3"]));

	const group = await consumer.ordered().nextGroup();
	expect(group?.start).toBe(GROUP);
	expect(await frames(group)).toEqual(["h0", "h1", "t2", "t3"]);
});

test("a tail that lands before its head waits for it", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();

	const tail = subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"]));
	await accept(fetching);
	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));
	await tail;

	const group = await consumer.ordered().nextGroup();
	expect(await frames(group)).toEqual(["h0", "h1", "t2"]);
});

test("a catalog written once is readable from the head alone", async () => {
	const { subscriber, consumer, fetching, fetch } = await join({ groupId: 0n, objectId: 0n });
	await accept(fetching);

	// No live stream ever comes: the group was written before the subscription.
	await subscriber.handleFetch(await head(fetch.requestId, ['{"video":{}}'], 0n));

	const group = await consumer.ordered().nextGroup();
	expect(group?.start).toBe(0n);
	expect(untext((await group?.readFrame())?.payload)).toBe('{"video":{}}');
});

test("an empty tail finishes a group the head already holds whole", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();
	await accept(fetching);

	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));
	const [header] = liveStream(GROUP, 2, []);
	header.flags = flags(false);
	await subscriber.handleGroup(header, new Reader(undefined, new Uint8Array(), VERSION));

	const group = await consumer.ordered().nextGroup();
	expect(await frames(group)).toEqual(["h0", "h1"]);
	expect(await group?.closed).toBeNull();
});

for (const outcome of ["a refused joining FETCH", "an empty joining FETCH"] as const) {
	test(`${outcome} costs only the group's head`, async () => {
		using clock = manual();
		const { subscriber, consumer, fetching, fetch, client } = await join();
		if (outcome === "an empty joining FETCH") {
			await accept(fetching);
			await subscriber.handleFetch(await head(fetch.requestId, []));
		} else {
			await refuse(fetching);
		}
		// No standalone FETCH follows: a relay that refuses the join has a bug of its own.
		expect(await opens(client, clock)).toBe(false);

		// The mid-group tail has nothing to stitch onto, so it is dropped; the next group plays.
		await subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"]));
		await subscriber.handleGroup(...liveStream(GROUP + 1n, 0, ["n0"]));

		const group = await consumer.ordered().nextGroup();
		expect(group?.start).toBe(GROUP + 1n);
		expect(await frames(group)).toEqual(["n0"]);
	});
}

test("a reader in sequence order with no delay budget skips headless groups", async () => {
	const { subscriber, consumer, fetching } = await join(
		undefined,
		withMax({ order: "ascending", delay: { max: null } }),
	);
	await refuse(fetching);

	// The joined group's head was refused, and the next group's stream starts mid-group.
	await subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"]));
	await subscriber.handleGroup(...liveStream(GROUP + 1n, 1, ["m1"]));
	await subscriber.handleGroup(...liveStream(GROUP + 2n, 0, ["n0"]));

	const group = await consumer.ordered().nextGroup();
	expect(group?.start).toBe(GROUP + 2n);
});

for (const version of VERSIONS) {
	for (const objectId of [0n, 2n]) {
		test(`draft ${version}: a group-0 reader skips the Largest group's cut tail after object ${objectId}`, async () => {
			const { subscriber, consumer, answer } = await subscribed(
				version,
				withMax({
					order: "ascending",
					delay: { max: null },
					ranges: [{ start: 0n }],
				}),
			);
			await answer({ groupId: 0n, objectId });
			// Largest is inclusive, including object 0: its following tail is no whole message.
			await subscriber.handleGroup(...liveStream(0n, Number(objectId) + 1, ["cut"], version));
			await subscriber.handleGroup(...liveStream(1n, 0, ["whole"], version));
			const group = await consumer.ordered().nextGroup();
			expect(group?.start).toBe(1n);
			expect(await frames(group)).toEqual(["whole"]);
		});
	}
}

test("a tail parked on a refused joining FETCH is dropped", async () => {
	const { subscriber, consumer, fetching } = await join();

	const tail = subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"]));
	await refuse(fetching);
	await tail;
	await subscriber.handleGroup(...liveStream(GROUP + 1n, 0, ["n0"]));

	const group = await consumer.ordered().nextGroup();
	expect(group?.start).toBe(GROUP + 1n);
});

test("a joining FETCH has no deadline of its own", async () => {
	using clock = manual();
	const { subscriber, consumer, fetching, fetch, client } = await join();

	const tail = subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"]));
	// Well past any request deadline: the FETCH is still out, and nothing else was sent.
	expect(await opens(client, clock, Duration.millis(60_000))).toBe(false);

	await accept(fetching);
	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));
	await tail;

	const group = await consumer.ordered().nextGroup();
	expect(group?.start).toBe(GROUP);
	expect(await frames(group)).toEqual(["h0", "h1", "t2"]);
});

test("a joining FETCH reset after FETCH_OK costs only the head", async () => {
	const { subscriber, consumer, fetching, peer } = await join();
	const started = now();

	const tail = subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"]));
	await accept(fetching);
	// No fetch stream ever comes.
	fetching.writer.reset(new Error("gone"));
	await tail;
	await subscriber.handleGroup(...liveStream(GROUP + 1n, 0, ["n0"]));
	await peer.writer.u53(PublishDone.id);
	const done = new PublishDone({ statusCode: PublishDoneStatus.TRACK_ENDED, streamCount: 2n, reasonPhrase: "done" });
	await done.encode(peer.writer, VERSION);

	// The parked tail was dropped and nothing holds the end open.
	const group = await consumer.recvGroup();
	expect(group?.start).toBe(GROUP + 1n);
	expect(await consumer.recvGroup()).toBeUndefined();
	expect(await consumer.closed).toBeNull();
	expect(now().since(started).lt(GRACE)).toBe(true);
});

test("SUBSCRIPTION_ENDED cancels a head nothing claimed", async () => {
	const { subscriber, consumer, fetching, fetch, peer } = await join();
	await accept(fetching);
	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));
	const group = await consumer.ordered().nextGroup();
	expect(group?.start).toBe(GROUP);

	// The group may run past the head upstream, so it must not read as whole.
	await subscriber.handleGroup(...liveStream(GROUP + 1n, 0, ["n0"]));
	await peer.writer.u53(PublishDone.id);
	const done = new PublishDone({
		statusCode: PublishDoneStatus.SUBSCRIPTION_ENDED,
		streamCount: 1n,
		reasonPhrase: "done",
	});
	await done.encode(peer.writer, VERSION);
	expect(await consumer.closed).toBeInstanceOf(Error);
	await expect(frames(group)).rejects.toThrow();
});

test("MALFORMED_TRACK fails the track as malformed, not as a relay bug", async () => {
	const { consumer, fetching, peer } = await join();
	await accept(fetching);

	await peer.writer.u53(PublishDone.id);
	const done = new PublishDone({
		statusCode: PublishDoneStatus.MALFORMED_TRACK,
		streamCount: 0n,
		reasonPhrase: "malformed track",
	});
	await done.encode(peer.writer, VERSION);
	expect(await consumer.closed).toMatchObject({ code: StreamCode.MalformedTrack });
});

test("a whole group that precedes the head wins the sequence", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();
	await accept(fetching);

	await subscriber.handleGroup(...liveStream(GROUP, 0, ["w0", "w1", "w2"]));
	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));

	const group = await consumer.ordered().nextGroup();
	expect(await frames(group)).toEqual(["w0", "w1", "w2"]);
});

test("a whole group for a headed sequence is refused, with its head", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();
	await accept(fetching);

	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));
	const group = await consumer.ordered().nextGroup();
	expect(group?.start).toBe(GROUP);
	await subscriber.handleGroup(...liveStream(GROUP, 0, ["w0"]));
	expect(await group?.closed).toBeInstanceOf(Error);
});

test("a head that does not meet its tail is refused", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();
	await accept(fetching);

	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));
	// Object 2 is missing.
	const group = await consumer.ordered().nextGroup();
	expect(group?.start).toBe(GROUP);
	await subscriber.handleGroup(...liveStream(GROUP, 3, ["t3"]));
	expect(await group?.closed).toBeInstanceOf(Error);
});

/** A head whose objects after the first spell Object ID Delta `delta` (flag 0x04, no Group ID). */
async function deltaHead(requestId: bigint, payloads: string[], delta: number) {
	const bytes = await Writer.collect(VERSION, async (w) => {
		await w.u62(requestId);
		for (const [object, payload] of payloads.entries()) {
			if (object === 0) {
				await new FetchFrame({ payload: text(payload), priority: 0 }).encode(
					w,
					{ group: GROUP, object, first: true },
					VERSION,
				);
				continue;
			}
			const p = text(payload);
			await w.write(new Uint8Array([0x04, delta, p.byteLength, ...p]));
		}
	});
	return new Reader(undefined, bytes, VERSION);
}

test("a head that spells Object ID Delta 1 is contiguous", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();
	await accept(fetching);

	await subscriber.handleFetch(await deltaHead(fetch.requestId, ["h0", "h1"], 1));
	await subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"]));

	const group = await consumer.ordered().nextGroup();
	expect(await frames(group)).toEqual(["h0", "h1", "t2"]);
});

test("a head that repeats an Object ID is dropped", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();
	await accept(fetching);

	await subscriber.handleFetch(await deltaHead(fetch.requestId, ["h0", "h0"], 0));

	expect(consumer.tryRecvGroup()).toBeUndefined();
	await subscriber.handleGroup(...liveStream(GROUP + 1n, 0, ["next"]));
	expect(await frames(await consumer.recvGroup())).toEqual(["next"]);
});

test("a tail that is only an End of Group finishes the head", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();
	await accept(fetching);

	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));
	const [header] = liveStream(GROUP, 2, []);
	header.flags = flags(false);
	// Object ID 2, an empty payload, then status End of Group.
	await subscriber.handleGroup(header, new Reader(undefined, new Uint8Array([2, 0, 3]), VERSION));

	const group = await consumer.ordered().nextGroup();
	expect(await frames(group)).toEqual(["h0", "h1"]);
	expect(await group?.closed).toBeNull();
});

test("a joining FETCH spanning another group drops the head", async () => {
	const { subscriber, consumer, fetching, fetch } = await join();
	await accept(fetching);

	const bytes = await Writer.collect(VERSION, async (w) => {
		await w.u62(fetch.requestId);
		await new FetchFrame({ payload: text("h0"), priority: 0 }).encode(
			w,
			{ group: GROUP, object: 0, first: true },
			VERSION,
		);
		await new FetchFrame({ payload: text("x0"), priority: 0 }).encode(
			w,
			{ group: GROUP + 1n, object: 0, first: false, previousGroup: GROUP },
			VERSION,
		);
	});
	await subscriber.handleFetch(new Reader(undefined, bytes, VERSION));

	expect(consumer.tryRecvGroup()).toBeUndefined();
	await subscriber.handleGroup(...liveStream(GROUP + 1n, 0, ["next"]));
	expect(await frames(await consumer.recvGroup())).toEqual(["next"]);
});

// Drafts 20 and 22 fill the current group; only draft 18 sends a joining FETCH.
for (const version of VERSIONS) {
	if (version === VERSION) continue;

	test(`${versionName(version)}: a join subscribes at Next Object with a StartGroup=1 fill, and sends no FETCH`, async () => {
		using clock = manual();
		const { subscribe, answer, client } = await subscribed(version);
		expect(subscribe.filter).toEqual({ kind: "nextObject" });
		expect(subscribe.fill).toEqual({ filter: { kind: "relative", groups: 1n }, rangeFilters: false });
		await answer({ groupId: GROUP, objectId: 1n });
		expect(await opens(client, clock)).toBe(false);
	});

	test(`${versionName(version)}: a fill and its tail stitch into one group`, async () => {
		const { subscriber, consumer, subscribe, answer } = await subscribed(version);
		await answer({ groupId: GROUP, objectId: 1n });

		const tail = subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"], version));
		// The fill names the SUBSCRIBE's own request.
		await subscriber.handleFetch(await head(subscribe.requestId, ["h0", "h1"], GROUP, version));
		await tail;

		const group = await consumer.ordered().nextGroup();
		expect(group?.start).toBe(GROUP);
		expect(await frames(group)).toEqual(["h0", "h1", "t2"]);
	});

	/** A fill's objects 0 and 1, then an End of Range through the rest of its group. */
	const ranged = (requestId: bigint, reason: EndOfRange) =>
		Writer.collect(version, async (w) => {
			await w.u62(requestId);
			for (const [object, payload] of ["h0", "h1"].entries())
				await new FetchFrame({ payload: text(payload), priority: 0 }).encode(
					w,
					{ group: GROUP, object, first: object === 0 },
					version,
				);
			const object = (1n << 62n) - 1n;
			// Draft-23 counts it from the prior object: the same group, past object 1.
			const at = hasGroupEnd(version) ? { group: 0n, object: object - 2n } : { group: GROUP, object };
			await new FetchEndOfRange({ reason, ...at }).encode(w, version);
		});

	test(`${versionName(version)}: a fill whose suffix was never produced keeps its head`, async () => {
		const { subscriber, consumer, subscribe, answer } = await subscribed(version);
		await answer({ groupId: GROUP, objectId: 1n });
		const bytes = await ranged(subscribe.requestId, EndOfRange.NonExistent);
		await subscriber.handleFetch(new Reader(undefined, bytes, version));
		await subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"], version));

		const group = await consumer.ordered().nextGroup();
		expect(group?.start).toBe(GROUP);
		expect(await frames(group)).toEqual(["h0", "h1", "t2"]);
	});

	test(`${versionName(version)}: a fill missing objects of its group joins at the next one`, async () => {
		const { subscriber, consumer, subscribe, answer } = await subscribed(version);
		await answer({ groupId: GROUP, objectId: 1n });
		const bytes = await ranged(subscribe.requestId, EndOfRange.Unknown);
		await subscriber.handleFetch(new Reader(undefined, bytes, version));
		await subscriber.handleGroup(...liveStream(GROUP + 1n, 0, ["n0"], version));

		const group = await consumer.ordered().nextGroup();
		expect(group?.start).toBe(GROUP + 1n);
		expect(await frames(group)).toEqual(["n0"]);
	});

	test(`${versionName(version)}: a fill that overtakes SUBSCRIBE_OK waits for it`, async () => {
		const { subscriber, consumer, subscribe, answer } = await subscribed(version);
		const fill = subscriber.handleFetch(await head(subscribe.requestId, ["h0", "h1"], GROUP, version));
		await answer({ groupId: GROUP, objectId: 1n });
		await fill;
		await subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"], version));

		const group = await consumer.ordered().nextGroup();
		expect(await frames(group)).toEqual(["h0", "h1", "t2"]);
	});

	test(`${versionName(version)}: a fill counts toward PUBLISH_DONE's Stream Count`, async () => {
		const { subscriber, consumer, subscribe, peer, answer } = await subscribed(version);
		await answer({ groupId: 0n, objectId: 0n });
		const started = now();
		await subscriber.handleFetch(await head(subscribe.requestId, ["catalog"], 0n, version));
		await peer.writer.u53(PublishDone.id);
		const done = new PublishDone({
			statusCode: PublishDoneStatus.TRACK_ENDED,
			streamCount: 1n,
			reasonPhrase: "done",
		});
		await done.encode(peer.writer, version);

		// The fill was the one stream counted, so the head is the whole group and the track ends.
		const group = await consumer.recvGroup();
		expect(group?.start).toBe(0n);
		expect(await frames(group)).toEqual(["catalog"]);
		expect(await consumer.recvGroup()).toBeUndefined();
		expect(await consumer.closed).toBeNull();
		expect(now().since(started).lt(GRACE)).toBe(true);
	});
}

test("a clean end finishes a head nothing claimed", () => {
	const t = new Tail();
	const j = new Join(0n, t);
	const producer = hooks.createEmpty(new track.Producer("catalog", {}), 0n);
	expect(j.open(() => producer)).toBe(producer);
	producer.writeFrame({ payload: text("c"), timestamp: Timestamp.unscaled(producer.start) });
	j.wrote();
	j.finish(producer);
	expect(j.outstanding).toBe(true);
	j.end();
	expect(producer.closed.peek()).toBeNull();
	expect(j.outstanding).toBe(false);
});

test("fetch objects decode as FetchFrame wrote them", async () => {
	const bytes = await Writer.collect(VERSION, async (w) => {
		await new FetchFrame({ payload: text("a"), priority: 0 }).encode(
			w,
			{ group: 5n, object: 0, first: true },
			VERSION,
		);
		await new FetchFrame({ payload: new Uint8Array(), priority: 0 }).encode(
			w,
			{ group: 5n, object: 1, first: false },
			VERSION,
		);
	});
	const reader = new Reader(undefined, bytes, VERSION);
	const first = await reader.decode((c) => decodeFetchObject(c));
	expect(first).toMatchObject({ kind: "object", group: 5n, object: 0, priority: 0, subgroup: "zero" });
	const second = await reader.decode((c) => decodeFetchObject(c));
	expect(second).toMatchObject({ kind: "object", group: undefined, object: undefined, payload: new Uint8Array() });
});

// End to end against the JS publisher, which answers the joining FETCH from its cache and
// serves a fill split from the subscription at Largest, as a strict relay does.
async function publishing(version: IetfVersion) {
	const origin = new OriginProducer();
	const pair = createMockTransportPair(ALPNS[version]);
	const url = new URL("https://localhost:4443/test");
	const [client, server] = await Promise.all([
		Connection.connect({ url, transport: pair.client }),
		Connection.accept({ transport: pair.server, url, publish: origin.consume() }),
	]);
	onTestFinished(() => {
		client.abort();
		server.abort();
	});

	const publication = origin.route(Path.from("room"));
	const broadcast = publication.broadcast;
	// Written once, before anyone subscribed, and left open: only the head can deliver it.
	const catalog = defined(broadcast.createTrack("catalog.json", { timescale: Timescale.MILLI }));
	hooks.appendNext(catalog).writeFrame(textFrame("catalog", Timestamp.fromMillis(0)));
	const video = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const group = hooks.appendNext(video);
	// Frame 0 at the group's key 0, which names it.
	group.writeFrame(textFrame("v0", Timestamp.fromMillis(0)));
	group.writeFrame(textFrame("v1", Timestamp.fromMillis(10)));

	const sent = jest.spyOn(Fetch.prototype, "encode");
	onTestFinished(() => sent.mockRestore());
	return { remote: wireOf(client).consume(Path.from("room")), group, sent };
}

for (const version of VERSIONS) {
	test(`${versionName(version)}: a late join reads a finished group with GROUP_FIN and an empty frame`, async () => {
		const { remote, group } = await publishing(version);
		group.writeFrame(textFrame("", Timestamp.fromMillis(10)));
		group.finishAt(10n);
		const video = remote.track("video").subscribe({
			ranges: [{ start: { live: { min: null, max: null } } }],
		});
		const received = await video.recvGroup();
		expect(await frames(received)).toEqual(["v0", "v1", ""]);
		expect(received?.end).toBe(10n);
		video.close();
	});

	test(`${versionName(version)}: a late JS subscriber gets a JS publisher's current groups from object 0`, async () => {
		const { remote, group, sent } = await publishing(version);
		const catalogGroup = await remote.track("catalog.json").subscribe().recvGroup();
		expect(catalogGroup?.start).toBe(0n);
		expect(untext((await catalogGroup?.readFrame())?.payload)).toBe("catalog");

		const videoGroup = await remote.track("video").subscribe().recvGroup();
		expect(videoGroup?.start).toBe(0n);
		group.writeFrame(textFrame("v2", Timestamp.fromMillis(20)));
		group.finish();
		expect(await frames(videoGroup)).toEqual(["v0", "v1", "v2"]);
		// Draft 18 sends a joining FETCH per track; drafts 20 and 22 request a fill.
		expect(sent.mock.calls).toHaveLength(version === VERSION ? 2 : 0);
	});
}

// A completed join must not remain a gate on the group's later cache misses.
test("an evicted joined group is fetched again as standalone history", async () => {
	const clock = manual();
	const { subscriber, consumer, fetching, fetch, client } = await join();
	await accept(fetching);
	await subscriber.handleFetch(await head(fetch.requestId, ["h0", "h1"]));
	await subscriber.handleGroup(...liveStream(GROUP, 2, ["t2"]));
	const first = await consumer.recvGroup();
	expect(await frames(first)).toEqual(["h0", "h1", "t2"]);
	first?.close();
	await subscriber.handleGroup(...liveStream(GROUP + 1n, 0, ["new"]));
	// Twice the model's 30-second idle cache window, with deterministic time.
	await clock.advance(Duration.millis(60_000));
	expect(hooks.cachedGroup(consumer, GROUP)).toBeUndefined();
	const broadcast = subscriber.consume(Path.from("room"));
	onTestFinished(() => broadcast.close());
	const pending = broadcast.track("video").fetchGroup(GROUP);
	const stream = await nextStream(client);
	expect(await stream.reader.u53()).toBe(Fetch.id);
	const standalone = await Fetch.decode(stream.reader, VERSION);
	expect(standalone.type.kind).toBe("standalone");
	await stream.writer.u53(FetchOk.id);
	await new FetchOk({ endOfTrack: false, endLocation: { group: GROUP, object: 3n } }).encode(stream.writer, VERSION);
	await subscriber.handleFetch(await head(standalone.requestId, ["h0", "h1", "t2"]));
	const group = await pending;
	expect(await frames(group)).toEqual(["h0", "h1", "t2"]);
	group.close();
	consumer.close();
});

test("a second fetch stream after the track ended leaves the first head to its own stream", () => {
	const j = new Join(0n, new Tail());
	j.end();
	const first = hooks.createEmpty(new track.Producer("catalog", {}), 0n);
	expect(j.open(() => first)).toBe(first);
	const second = hooks.createEmpty(new track.Producer("catalog", {}), 0n);
	expect(j.open(() => second)).toBeUndefined();
	// The second stream, discarding, ends first: the head is still the first stream's.
	j.finish(undefined);
	expect(first.closed.peek()).toBeUndefined();
	first.writeFrame({ payload: text("c"), timestamp: Timestamp.unscaled(first.start) });
	j.finish(first);
	expect(first.closed.peek()).toBeNull();
});

test("a discarding second fetch stream leaves a head being written alone", () => {
	const j = new Join(0n, new Tail());
	const first = hooks.createEmpty(new track.Producer("catalog", {}), 0n);
	expect(j.open(() => first)).toBe(first);
	expect(j.open(() => hooks.createEmpty(new track.Producer("catalog", {}), 0n))).toBeUndefined();
	j.fail(new Error("reset"), undefined);
	expect(first.closed.peek()).toBeUndefined();
	expect(j.pending).toBe(false);
	expect(j.outstanding).toBe(true);
});
