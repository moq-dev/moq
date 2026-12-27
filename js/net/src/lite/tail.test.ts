import { describe, expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { useManualClock } from "../clock.test-util.ts";
import { ProtocolViolation, StreamCode, StreamError, toTransport } from "../error.ts";
import type { Consumer as GroupConsumer } from "../group.ts";
import { randomHop } from "../hop.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair, frameText, settlesWithin } from "../mock.ts";
import * as Path from "../path.ts";
import { Front } from "../resume.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale } from "../time.ts";
import type { Range } from "../track.ts";
import { Group as GroupMessage } from "./group.ts";
import { StreamId } from "./stream.ts";
import {
	type Edge,
	encodeSubscribeResponse,
	Subscribe,
	SubscribeDrop,
	SubscribeEnd,
	SubscribeOld,
	type SubscribeResponse,
	SubscribeSkip,
	SubscribeStart,
	SubscribeUpdate,
} from "./subscribe.ts";
import { Subscriber } from "./subscriber.ts";
import { TrackInfo, Track as TrackMessage } from "./track.ts";
import { ALPN_05, hasLengthFirst, hasRanges, hasSkip, Version } from "./version.ts";

const manual = useManualClock();

// The subscription's max delay, which is also how long it waits for a group that never arrives.
const GRACE = Duration.millis(100);

/**
 * One lite-05+ frame: a timestamp delta of `delta` milliseconds, then the length-prefixed
 * payload. Lite-07 leads with the size plus one instead, and omits the delta of a group's first
 * frame, which sits at the group's start.
 */
function frame(payload: string, version: Version, delta: number | undefined): Uint8Array {
	const bytes = new TextEncoder().encode(payload);
	// Every field is under 64, so each is a one-byte varint; lite-05/06 zigzag-encode the delta.
	if (delta !== undefined && (delta < 0 || delta >= 32)) throw new RangeError("a one-byte delta only");
	if (hasLengthFirst(version)) {
		const header = delta === undefined ? [bytes.byteLength + 1] : [bytes.byteLength + 1, delta];
		return new Uint8Array([...header, ...bytes]);
	}
	if (delta === undefined) throw new RangeError("lite-05/06 always carry a delta");
	return new Uint8Array([delta * 2, bytes.byteLength, ...bytes]);
}

/**
 * A group stream the test writes by hand for subscription `subscribe`, handed to the subscriber as
 * if it arrived. Its first frame starts at `sequence` milliseconds, so group starts strictly
 * increase with their keys.
 */
function groupStream(subscriber: Subscriber, key: bigint, subscribe = 0n) {
	let controller!: ReadableStreamDefaultController<Uint8Array>;
	const readable = new ReadableStream<Uint8Array>({ start: (c) => (controller = c) });
	const handled = subscriber.runGroup(
		new GroupMessage({ subscribe, key: key }),
		new Reader(readable, undefined, subscriber.version),
	);
	let first = true;
	return {
		write: (payload: string) => {
			// Lite-07 omits the first delta, its frame sitting at the group's start.
			const at = !first ? 0 : hasLengthFirst(subscriber.version) ? undefined : Number(key);
			controller.enqueue(frame(payload, subscriber.version, at));
			first = false;
		},
		finish: (end?: bigint) => {
			if (end !== undefined) controller.enqueue(new Uint8Array([0, Number(end - key)]));
			controller.close();
		},
		// With a code, as a publisher resets.
		reset: () => controller.error(toTransport(StreamCode.Cancel, "reset")),
		handled,
	};
}

/**
 * A lite-05+ subscriber with one track subscribed, whose publisher the test plays by hand:
 * it answers TRACK_INFO, then writes whatever responses the test asks for on the subscribe
 * stream and FINs it when told.
 */
async function subscribed(version: Version, maxDelay: Duration | null = GRACE, range?: Range) {
	const pair = createMockTransportPair(ALPN_05);
	const subscriber = new Subscriber(pair.client, version, randomHop());
	const track = subscriber.consume(Path.from("room")).track("video");
	const reader = track.subscribe(withMax({ delay: { max: maxDelay }, ranges: range && [range] }));

	const info = await Stream.accept(pair.server, version);
	if (!info) throw new Error("the subscriber never asked for TRACK_INFO");
	expect(await info.reader.u53()).toBe(StreamId.Track);
	await TrackMessage.decode(info.reader, version);
	await new TrackInfo({ maxAge: 60_000, timescale: Timescale.MILLI }).encode(info.writer, version);
	info.close();

	const sub = await Stream.accept(pair.server, version);
	if (!sub) throw new Error("the subscriber never subscribed");
	expect(await sub.reader.u53()).toBe(StreamId.Subscribe);
	await Subscribe.decode(sub.reader, version);

	return {
		subscriber,
		track,
		reader,
		respond: (resp: SubscribeResponse) => encodeSubscribeResponse(sub.writer, resp, version),
		update: () => SubscribeUpdate.decode(sub.reader, version),
		fin: () => sub.writer.close(),
		subscriberFin: () => sub.reader.done(),
		reset: (error: Error) => sub.writer.reset(error),
		// The next stream the subscriber opens, such as a recovery's SUBSCRIBE.
		accept: () => Stream.accept(pair.server, version),
	};
}

/** Read one group to its end, or the error it ended with. */
async function readAll(group: GroupConsumer | undefined): Promise<string[]> {
	if (!group) throw new Error("no group");
	const payloads: string[] = [];
	for (;;) {
		const frame = await group.readFrame().then(frameText);
		if (frame === undefined) return payloads;
		payloads.push(frame);
	}
}

/**
 * The SUBSCRIBE_START answering range `id` at `start`: on lite-07 with `largest`, by default that
 * the track has no group yet, which a range following the live edge may be answered with.
 */
function answer(version: Version, start: bigint | undefined, id = 0n, largest: Edge = "empty"): SubscribeStart {
	return new SubscribeStart({ id, start, largest: hasRanges(version) ? largest : "unknown" });
}

/** Let every pending microtask run, so a parked read gets a turn without a timer. */
const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

describe.each([Version.DRAFT_05, Version.DRAFT_06, Version.DRAFT_07])("%s", (version) => {
	// A lite-05/06 copy answers live subscriptions alone, so only lite-07 asks from a key.
	test.if(hasRanges(version))("the source start waits for SUBSCRIBE_START where it resolves the start", async () => {
		const { reader, respond } = await subscribed(version, GRACE, { start: 2n });
		// The accepted copy registers once the SUBSCRIBE write resolves, which can trail the publisher
		// reading it, so let that run before asking where the source starts.
		await settle();
		expect(hooks.sourceStart(reader)).toBe("pending");
		await respond({ start: answer(version, 3n) });
		await settle();
		expect(hooks.sourceStart(reader)).toBe(3n);
		reader.close();
	});

	test("a group stream that arrives after the subscribe stream's FIN is delivered", async () => {
		const { subscriber, reader, respond, fin } = await subscribed(version);
		await respond({ start: answer(version, 0n) });
		const first = groupStream(subscriber, 0n);
		first.write("0.0");
		first.finish();
		await respond({ end: new SubscribeEnd(2n) });
		await fin();

		// The end is known before the last group arrives.
		expect(await reader.finished()).toEqual({ group: 2n, frame: 0 });

		// QUIC does not order streams, so group 1 lands after the FIN.
		const late = groupStream(subscriber, 1n);
		late.write("1.0");
		late.finish();

		expect(await readAll(await reader.recvGroup())).toEqual(["1.0"]);
		expect(await readAll(await reader.recvGroup())).toEqual(["0.0"]);
		expect(await reader.recvGroup()).toBeUndefined();
		expect(await reader.closed).toBeNull();
		expect(hooks.subscriberEnd(reader)).toEqual({ group: 2n, frame: 0 });
	});

	test("a group read across the subscribe stream's FIN is delivered whole", async () => {
		const { subscriber, reader, respond, fin } = await subscribed(version);
		await respond({ start: answer(version, 0n) });
		const group = groupStream(subscriber, 0n);
		group.write("0.0");

		await respond({ end: new SubscribeEnd(1n) });
		await fin();
		const received = await reader.recvGroup();
		expect(await received?.readFrame().then(frameText)).toBe("0.0");

		// The FIN does not end the group: only its own stream does.
		group.write("0.1");
		group.finish();
		expect(await readAll(received)).toEqual(["0.1"]);
		expect(await reader.recvGroup()).toBeUndefined();
		expect(await reader.closed).toBeNull();
	});

	test("a group reset after the subscribe stream's FIN is not presented as complete", async () => {
		const { subscriber, reader, respond, fin } = await subscribed(version);
		await respond({ start: answer(version, 0n) });
		const group = groupStream(subscriber, 0n);
		group.write("0.0");
		await respond({ end: new SubscribeEnd(1n) });
		await fin();

		const received = await reader.recvGroup();
		expect(await received?.readFrame().then(frameText)).toBe("0.0");
		group.reset();
		await expect(received?.readFrame().then(frameText) ?? Promise.resolve()).rejects.toThrow();

		// The track still ends cleanly: the group was accounted for, as a reset.
		expect(await reader.recvGroup()).toBeUndefined();
		expect(await reader.closed).toBeNull();
	});

	// Lite-07 waits out no grace: its publisher names every start, so no group goes missing unnamed.
	const graced = hasSkip(version) ? test.skip : test;
	graced("readers hold at a missing group until the grace settles the subscription", async () => {
		// The test advances this clock explicitly, without a wall-clock timer.
		const clock = manual();

		let subscriber: Subscriber | undefined;
		try {
			const sub = await subscribed(version);
			subscriber = sub.subscriber;
			const { reader, respond, fin } = sub;
			// History from the oldest group, which owes group 0 until the subscription settles.
			const ordered = reader.fork({ ranges: [{}] }).ordered();
			await respond({ start: answer(version, 0n) });
			const group = groupStream(subscriber, 1n);
			group.write("1.0");
			group.finish();
			await group.handled;
			await respond({ end: new SubscribeEnd(2n) });
			await fin();

			// Group 0 has no header, so accounting still waits, and its stream may yet
			// land behind group 1's. Both readers wait, with the ordered reader holding
			// group 1 until the grace gives up on the owed hole.
			expect((await reader.recvGroup())?.start).toBe(1n);
			let ended = false;
			const held = reader.recvGroup().finally(() => (ended = true));
			const orderedHeld = ordered.readFrame().then(frameText);
			let orderedReady = false;
			void orderedHeld.then(() => (orderedReady = true));
			await settle();
			expect(orderedReady).toBe(false);
			await settle();
			expect(ended).toBe(false);
			expect(reader.closed.peek()).toBeUndefined();
			expect(hooks.subscriberEnd(reader)).toEqual({ group: 2n, frame: 0 });

			// The grace gives up on group 0, and the settled subscription ends the reader.
			expect(await clock.drive(orderedHeld)).toBe("1.0");
			expect(await clock.drive(held)).toBeUndefined();
			expect(await ordered.readFrame().then(frameText)).toBeUndefined();
			expect(await reader.closed).toBeNull();
			ordered.close();
		} finally {
			subscriber?.close();
		}
	});

	// QUIC does not order streams, so a lower group's stream can land after a higher one and
	// after SUBSCRIBE_END. The reader receives it before its end, which then comes at once.
	test("a lower group that lands after SUBSCRIBE_END reaches the reader", async () => {
		// History from the oldest group, which reaches group 0 whenever it lands.
		const { subscriber, reader, respond, fin } = await subscribed(version, null);
		await respond({ start: answer(version, 0n) });
		const high = groupStream(subscriber, 1n);
		high.finish();
		await high.handled;
		await respond({ end: new SubscribeEnd(2n) });
		expect(await reader.finished()).toEqual({ group: 2n, frame: 0 });

		expect((await reader.recvGroup())?.start).toBe(1n);
		// Asked before group 0 lands: a reader that ended early returns nothing.
		const held = reader.recvGroup();

		const low = groupStream(subscriber, 0n);
		low.write("0.0");
		low.finish();
		await low.handled;
		const late = await held;
		expect(late?.start).toBe(0n);
		expect(await late?.readFrame().then(frameText)).toBe("0.0");
		expect(await reader.recvGroup()).toBeUndefined();

		await fin();
		expect(await reader.closed).toBeNull();
		subscriber.close();
	});

	test("a subscription ends without waiting once every group is accounted for", async () => {
		using clock = manual();
		// A max delay far past the test's patience: only the accounting may end it.
		const { subscriber, reader, respond, fin } = await subscribed(version, Duration.millis(60_000));
		await respond({ start: answer(version, 0n) });
		// Lite-07 settles the group for readers only with a skip: any other drop is the
		// subscription's alone, so a reader would ask a fill for it.
		const start = 0n;
		const end = 1n;
		await respond(
			version === Version.DRAFT_07
				? { skip: new SubscribeSkip({ start, end }) }
				: { drop: new SubscribeDrop({ start, end }) },
		);
		const group = groupStream(subscriber, 1n);
		group.write("1.0");
		group.finish();
		await respond({ end: new SubscribeEnd(2n) });
		await fin();

		expect((await reader.recvGroup())?.start).toBe(1n);
		expect(await settlesWithin(reader.recvGroup(), clock, Duration.millis(1000))).toBe(true);
		expect(await reader.closed).toBeNull();
	});

	test("a SUBSCRIBE_DROP ends a group still arriving, before the FIN", async () => {
		const { subscriber, reader, respond } = await subscribed(version, Duration.millis(60_000));
		await respond({ start: answer(version, 0n) });
		const arriving = groupStream(subscriber, 0n);
		arriving.write("0.0");
		const group = await reader.recvGroup();
		expect(await group?.readFrame().then(frameText)).toBe("0.0");

		await respond({ drop: new SubscribeDrop({ start: 0n, end: 1n }) });
		const err = await group
			?.readFrame()
			.then(frameText)
			.then(
				() => undefined,
				(err: unknown) => err,
			);
		expect(err).toBeInstanceOf(StreamError);
		expect((err as StreamError).code).toBe(version === Version.DRAFT_07 ? StreamCode.Cancel : StreamCode.Old);
		expect(reader.closed.peek()).toBeUndefined();

		// The track goes on: the next group still reaches the reader.
		const following = groupStream(subscriber, 1n);
		following.write("1.0");
		const next = await reader.recvGroup();
		expect(next?.start).toBe(1n);
		expect(await next?.readFrame().then(frameText)).toBe("1.0");
		subscriber.close();
	});

	test("a subscription that served nothing ends at SUBSCRIBE_END", async () => {
		using clock = manual();
		const { reader, respond, fin } = await subscribed(version, Duration.millis(60_000));
		await respond({ end: new SubscribeEnd(0n) });
		await fin();

		expect(await settlesWithin(reader.recvGroup(), clock, Duration.millis(1000))).toBe(true);
		expect(await reader.closed).toBeNull();
		expect(hooks.subscriberEnd(reader)).toEqual({ group: 0n, frame: 0 });
	});

	// lite-05 specified an inclusive end, so there the group costs only its own stream.
	test(`a group at or past SUBSCRIBE_END ${version === Version.DRAFT_05 ? "is dropped" : "aborts the track"}`, async () => {
		using clock = manual();
		const { subscriber, reader, respond } = await subscribed(version);
		await respond({ start: answer(version, 0n) });
		await respond({ end: new SubscribeEnd(2n) });
		expect(await reader.finished()).toEqual({ group: 2n, frame: 0 });

		const handled = groupStream(subscriber, 2n).handled;
		if (version === Version.DRAFT_05) {
			await handled;
			expect(await settlesWithin(Promise.resolve(reader.closed), clock, Duration.millis(50))).toBe(false);
		} else {
			// The violation escapes to the connection, which closes the session on it.
			expect(
				await handled.then(
					() => undefined,
					(err: unknown) => err,
				),
			).toBeInstanceOf(ProtocolViolation);
			expect(await reader.closed).toBeInstanceOf(ProtocolViolation);
		}
	});

	test.if(hasRanges(version))("a floor below SUBSCRIBE_START owes nothing below it", async () => {
		using clock = manual();
		const { subscriber, reader, respond, fin } = await subscribed(version, Duration.millis(60_000), {
			start: 1n,
		});
		await respond({ start: answer(version, 3n) });
		const group = groupStream(subscriber, 3n);
		group.finish();
		await group.handled;
		expect((await reader.recvGroup())?.start).toBe(3n);
		// The reader still asks for the groups below, which nothing asks upstream for: lite-07 asks its
		// range from a time, which the start lands at group 3, so nothing below is owed.
		const ended = reader.recvGroup();
		await respond({ end: new SubscribeEnd(4n) });
		await fin();
		expect(await settlesWithin(ended, clock, Duration.millis(1000))).toBe(true);
		expect(await reader.closed).toBeNull();
	});

	// Lite-07 answers the lowered range with a SUBSCRIBE_START of its own, so what it newly asked for
	// is waited for past the FIN.
	test.if(hasRanges(version))("a lowered floor owes the groups it newly asked for", async () => {
		using clock = manual();
		const maxDelay = Duration.millis(60_000);
		const { subscriber, respond, update, fin, subscriberFin } = await subscribed(version, maxDelay, {
			start: 3n,
		});
		await respond({ start: answer(version, 3n) });
		const group = groupStream(subscriber, 3n);
		group.write("3.0");
		group.finish();
		await group.handled;

		// A second reader lowers the floor, which the subscription forwards as an update.
		const lower = subscriber
			.consume(Path.from("room"))
			.track("video")
			.subscribe(withMax({ delay: { max: maxDelay }, ranges: [{ start: 1n }] }));
		// Lite-07 retires the range and adds the lowered one, whose start SUBSCRIBE_START reports.
		const lowered = await update();
		// A group key goes out as the time it starts at.
		expect([lowered.remove, lowered.ranges]).toEqual([[0n], [{ start: { time: 1n } }]]);
		await respond({ start: answer(version, 1n, 1n) });
		await respond({ end: new SubscribeEnd(4n) });
		await fin();
		// Long enough for a subscription that owed nothing more to have ended.
		expect(await settlesWithin(subscriberFin(), clock, Duration.millis(50))).toBe(false);

		// QUIC does not order streams, so the lowered groups land after the FIN.
		for (const key of [1n, 2n]) {
			const late = groupStream(subscriber, key);
			late.write(`${key}.0`);
			late.finish();
			await late.handled;
		}

		const received: bigint[] = [];
		for (;;) {
			const next = await lower.recvGroup();
			if (!next) break;
			received.push(next.start);
		}
		expect(received).toContain(1n);
		expect(received).toContain(2n);
		expect(await lower.closed).toBeNull();
	});

	// lite-05 specified an inclusive end, and @moq/net 0.1.3 to 0.1.9 sent one, so there an end
	// below a received group only costs the early boundary.
	test(`a SUBSCRIBE_END below a group already received ${version === Version.DRAFT_05 ? "finishes clean" : "aborts the track"}`, async () => {
		using clock = manual();
		const { subscriber, reader, respond, fin } = await subscribed(version);
		await respond({ start: answer(version, 0n) });
		const group = groupStream(subscriber, 3n);
		group.finish();
		await group.handled;
		await respond({ end: new SubscribeEnd(2n) });

		if (version === Version.DRAFT_05) {
			await fin();
			// Groups 0 and 1 never arrive, so the subscription ends once their grace runs out.
			expect(await clock.drive(Promise.resolve(reader.closed))).toBeNull();
			expect((await reader.recvGroup())?.start).toBe(3n);
			const end = reader.recvGroup();
			expect(await settlesWithin(end, clock, Duration.ZERO)).toBe(true);
			expect(await end).toBeUndefined();
			reader.close();
		} else {
			expect(await reader.closed).toBeInstanceOf(ProtocolViolation);
		}
	});
});

// The publisher answers a missing group on both the subscription a fetch's update lowered and the
// fill's recovery: the recovery, asked with no max delay, says what the reader gets, whichever lands
// first, and its own trailing SUBSCRIBE_DROP leaves the START's answer standing. Mirrors the Rust
// `a_fill_recovery_answers_a_group_the_subscription_drops`.
describe.each([Version.DRAFT_05, Version.DRAFT_06])("%s: a fill's recovery", (version) => {
	async function fixture(bounded = false) {
		// A reader of group 2 alone, as an earlier fetch asks.
		const { subscriber, track, reader, respond, accept, fin, subscriberFin } = bounded
			? await subscribed(version, GRACE)
			: await subscribed(version, null, { start: 2n, end: 2n });
		await respond({ start: answer(version, 2n) });
		const held = groupStream(subscriber, 2n);
		held.write("2.0");
		held.finish();
		await held.handled;
		expect(await readAll(await reader.recvGroup())).toEqual(["2.0"]);

		return { subscriber, track, reader, respond, accept, fin, subscriberFin };
	}

	async function open({ track, accept }: Awaited<ReturnType<typeof fixture>>, clock: ReturnType<typeof manual>) {
		const fetching = track.fetchGroup(1n);
		const failure = fetching.then(
			() => undefined,
			(err: unknown) => err,
		);
		const opening = accept();
		expect(await settlesWithin(opening, clock, Duration.ZERO)).toBe(true);
		const recovery = await opening;
		if (!recovery) throw new Error("the fill never opened a recovery");
		expect(await recovery.reader.u53()).toBe(StreamId.Subscribe);
		const { id } = await Subscribe.decode(recovery.reader, version);
		return { fetching, failure, recovery, id };
	}

	test("answers a group its subscription drops meanwhile", async () => {
		using clock = manual();
		const feed = await fixture();
		const { reader, respond } = feed;
		const { failure: fetching, recovery } = await open(feed, clock);

		// The subscription's drop lands first.
		await respond({ drop: new SubscribeDrop({ start: 1n, end: 2n }) });
		await settle();
		expect(await settlesWithin(fetching, clock, Duration.ZERO)).toBe(false);

		// The recovery starts past the group and names it dropped too in the same read, as a publisher
		// holding the drop until its start does.
		const chunks: Uint8Array[] = [];
		const buffer = new Writer(new WritableStream({ write: (chunk) => void chunks.push(chunk.slice()) }), version);
		await encodeSubscribeResponse(buffer, { start: answer(version, 2n) }, version);
		await encodeSubscribeResponse(buffer, { drop: new SubscribeDrop({ start: 1n, end: 2n }) }, version);
		await recovery.writer.write(new Uint8Array(chunks.flatMap((chunk) => [...chunk])));
		recovery.writer.close();
		expect(await settlesWithin(fetching, clock, Duration.ZERO)).toBe(true);
		expect(await fetching).toMatchObject({ code: StreamCode.NotFound });
		reader.close();
	});

	test("a fetch after END and FIN can start the first recovery", async () => {
		using clock = manual();
		const feed = await fixture(true);
		const skips = feed.reader.fork({ ranges: [{}] }).ordered();
		const pending = skips.nextSkip();
		await feed.respond({ end: new SubscribeEnd(3n) });
		await feed.fin();
		await feed.subscriberFin();
		await settle();
		expect(await settlesWithin(pending, clock, Duration.ZERO)).toBe(true);
		expect(await pending).toBeUndefined();
		skips.close();
		const { failure, recovery } = await open(feed, clock);
		await encodeSubscribeResponse(recovery.writer, { start: answer(version, 2n) }, version);
		recovery.writer.close();
		expect(await failure).toMatchObject({ code: StreamCode.NotFound });
		feed.reader.close();
	});

	test("a late bounded drop leaves a miss retryable", async () => {
		using clock = manual();
		const feed = await fixture(true);
		for (const attempt of [1, 2]) {
			const { failure, recovery } = await open(feed, clock);
			await encodeSubscribeResponse(recovery.writer, { start: answer(version, 2n) }, version);
			recovery.writer.close();
			expect(await failure).toMatchObject({ code: StreamCode.NotFound });
			if (attempt === 1) {
				await feed.respond({ drop: new SubscribeDrop({ start: 1n, end: 2n }) });
				await settle();
			}
		}
		feed.reader.close();
	});

	test("a routed reader waits for a recovery across END and FIN", async () => {
		using clock = manual();
		const feed = await fixture(true);
		const front = new Front();
		front.serve(feed.subscriber.consume(Path.from("room")));
		const reader = front.consumer.track("video").subscribe(withMax({ ranges: [{ start: 1n, end: 1n }] }));
		const read = reader.recvGroup();
		const { fetching, recovery, id } = await open(feed, clock);
		await feed.respond({ end: new SubscribeEnd(3n) });
		await feed.fin();
		await feed.subscriberFin();
		await settle();
		await encodeSubscribeResponse(recovery.writer, { start: answer(version, 1n) }, version);
		const arriving = groupStream(feed.subscriber, 1n, id);
		arriving.write("1.0");
		arriving.finish();
		await arriving.handled;
		recovery.writer.close();
		expect(await readAll(await read)).toEqual(["1.0"]);
		(await fetching).close();
		reader.close();
		front.consumer.close();
		feed.reader.close();
	});

	test.each([true, false])("a late drop leaves the recovery streaming (bounded %s)", async (bounded) => {
		using clock = manual();
		const feed = await fixture(bounded);
		const { fetching, recovery, id } = await open(feed, clock);
		await encodeSubscribeResponse(recovery.writer, { start: answer(version, 1n) }, version);
		const arriving = groupStream(feed.subscriber, 1n, id);
		arriving.write("1.0");
		const group = await fetching;
		expect(await group.readFrame().then(frameText)).toBe("1.0");
		await feed.respond({ drop: new SubscribeDrop({ start: 1n, end: 2n }) });
		await settle();
		arriving.write("1.1");
		arriving.finish();
		expect(await readAll(group)).toEqual(["1.1"]);
		await arriving.handled;
		recovery.writer.close();
		feed.reader.close();
	});
});

// Recording the OLD for a group a fill asked for is what lets a wider reader ask for it: once the
// reader that filled it leaves, its recovery goes too, and only the record says the feed owes
// nothing. Mirrors the Rust `an_old_group_a_fill_asked_for_is_still_owed_a_wider_reader`.
test.each([true, false])(
	"lite-07 a wider reader asks for what a left fill's OLD named (waits first %s)",
	async (first) => {
		using clock = manual();
		const version = Version.DRAFT_07;
		const budget = Duration.millis(1000);
		const { subscriber, track, reader, respond, update, accept } = await subscribed(version, budget, { end: 10n });
		await respond({ start: answer(version, 0n) });
		for (const key of [0n, 3n]) {
			const group = groupStream(subscriber, key);
			group.write(`${key}.0`);
			group.finish();
			await group.handled;
		}

		const leaving = new AbortController();
		const fetching = track.fetchGroup(1n, { signal: leaving.signal }).catch((err: unknown) => err);
		const asked = update();
		expect(await settlesWithin(asked, clock, Duration.ZERO)).toBe(true);
		await asked;

		const join = async () => {
			const wider = track.subscribe({ ranges: [{ start: 0n, end: 3n }] }).ordered();
			expect(await readAll(await wider.nextGroup())).toEqual(["0.0"]);
			return wider;
		};
		const early = first ? await join() : undefined;
		await respond({ old: new SubscribeOld({ start: 1n, end: 3n, maxAge: budget.asMillis() }) });
		expect(await accept()).toBeDefined();
		leaving.abort();
		await fetching;
		await settle();
		const wider = early ?? (await join());
		const next = wider.nextGroup();

		const opening = accept();
		expect(await settlesWithin(opening, clock, Duration.ZERO)).toBe(true);
		const recovery = await opening;
		if (!recovery) throw new Error("the wider reader never asked");
		expect(await recovery.reader.u53()).toBe(StreamId.Subscribe);
		const ask = await Subscribe.decode(recovery.reader, version);
		await encodeSubscribeResponse(recovery.writer, { start: answer(version, 1n) }, version);
		const arriving = groupStream(subscriber, 1n, ask.id);
		arriving.write("1.0");
		arriving.finish();
		await arriving.handled;
		expect(await readAll(await next)).toEqual(["1.0"]);
		wider.close();
		reader.close();
		subscriber.close();
	},
);

// A SUBSCRIBE_OLD settles a reader no wider than the budget it names, even on a group another
// reader's fill asked for, while that fill still waits for its own recovery.
test("lite-07 SUBSCRIBE_OLD settles a narrow reader, not the fetch that asked for the group", async () => {
	using clock = manual();
	const version = Version.DRAFT_07;
	const budget = Duration.millis(1000);
	// A live join reaching back to the oldest group, which settles on a drop judged under its budget.
	const { subscriber, track, reader, respond, update, accept } = await subscribed(version, budget, { end: 10n });
	await respond({ start: answer(version, 0n) });
	const newest = groupStream(subscriber, 3n);
	newest.write("3.0");
	newest.finish();
	await newest.handled;
	expect(await readAll(await reader.recvGroup())).toEqual(["3.0"]);

	// A fetch of group 1 rides the subscription as a fill of its own range.
	const fetching = track.fetchGroup(1n);
	const asked = update();
	expect(await settlesWithin(asked, clock, Duration.ZERO)).toBe(true);
	await asked;

	await respond({ old: new SubscribeOld({ start: 1n, end: 3n, maxAge: budget.asMillis() }) });
	await settle();
	expect(hooks.nextSettledDrop(reader, 1n, 3n)).toMatchObject({ start: 1n, end: 3n });

	// START and OLD may arrive in separate reads. Only the latter names the refusal.
	const recovery = await accept();
	if (!recovery) throw new Error("the fill never opened a recovery");
	expect(await recovery.reader.u53()).toBe(StreamId.Subscribe);
	await Subscribe.decode(recovery.reader, version);
	const verdict = fetching.catch((err: unknown) => err);
	await encodeSubscribeResponse(recovery.writer, { start: answer(version, undefined) }, version);
	await settle();
	await encodeSubscribeResponse(
		recovery.writer,
		{
			old: new SubscribeOld({ start: 1n, end: 2n, maxAge: budget.asMillis() }),
		},
		version,
	);
	await recovery.writer.close();
	expect(await verdict).toMatchObject({ code: StreamCode.Old });
	reader.close();
	subscriber.close();
});

test("lite-07 settles a skipped group with SUBSCRIBE_DROP", async () => {
	using clock = manual();
	const { subscriber, reader, respond, fin } = await subscribed(Version.DRAFT_07, Duration.millis(60_000));
	await respond({ start: answer(Version.DRAFT_07, 0n) });
	for (const key of [0n, 2n]) {
		const group = groupStream(subscriber, key);
		group.write(`${key}.0`);
		group.finish();
		await group.handled;
	}
	await respond({ end: new SubscribeEnd(3n) });
	await respond({ skip: new SubscribeSkip({ start: 1n, end: 2n }) });
	await fin();

	expect((await reader.recvGroup())?.start).toBe(2n);
	expect((await reader.recvGroup())?.start).toBe(0n);
	expect(await settlesWithin(reader.recvGroup(), clock, Duration.millis(1000))).toBe(true);
	expect(await reader.closed).toBeNull();
});

test.each(["answer", "refusal"])("lite-07 late time probe after FIN: %s", async (result) => {
	using clock = manual();
	const version = Version.DRAFT_07;
	const { subscriber, track, reader, respond, fin, subscriberFin, accept } = await subscribed(version, null, {
		start: 4n,
	});
	const edge = { position: { group: 4n, frame: 0 }, ended: true };
	await respond({ start: answer(version, 4n, 0n, edge) });
	const last = groupStream(subscriber, 4n);
	last.write("4.0");
	last.finish();
	await last.handled;
	expect(await readAll(await reader.recvGroup())).toEqual(["4.0"]);
	await respond({ end: new SubscribeEnd(5n) });
	expect(await settlesWithin(subscriberFin(), clock, Duration.ZERO)).toBe(true);

	// The original publisher half is still open. Time 3 can only be placed by a new request.
	const subscribe = () => track.subscribe({ ranges: [{ start: 3n, end: 3n }] });
	const late = subscribe();
	const pending = late.recvGroup();
	const opening = accept();
	expect(await settlesWithin(opening, clock, Duration.ZERO)).toBe(true);
	const stream = await opening;
	if (!stream) throw new Error("the reader never opened a time probe");
	expect(await stream.reader.u53()).toBe(StreamId.Subscribe);
	const ask = await Subscribe.decode(stream.reader, version);
	expect(ask.ranges).toHaveLength(1);
	expect(ask.ranges?.[0].start).toEqual({ time: 3n });
	expect(ask.ranges?.[0].end).toEqual({ time: 3n });
	expect(await stream.reader.done()).toBe(true);
	if (result === "refusal") {
		// Both readers already waiting share the refusal, even if one has not polled it.
		const waiting = subscribe();
		await settle();
		stream.writer.reset(new StreamError(StreamCode.NotFound));
		expect(await settlesWithin(pending, clock)).toBe(true);
		await expect(pending).rejects.toMatchObject({ code: StreamCode.NotFound });

		const later = subscribe();
		const retry = accept();
		expect(await settlesWithin(retry, clock)).toBe(true);
		const fresh = await retry;
		if (!fresh) throw new Error("the later reader never opened a fresh probe");
		expect(await fresh.reader.u53()).toBe(StreamId.Subscribe);
		const askedAgain = await Subscribe.decode(fresh.reader, version);
		expect(askedAgain.id).not.toBe(ask.id);
		expect(askedAgain.ranges).toEqual(ask.ranges);
		expect(await fresh.reader.done()).toBe(true);
		fresh.writer.reset(new StreamError(StreamCode.Cancel));
		await expect(later.recvGroup()).rejects.toMatchObject({ code: StreamCode.Cancel });
		await expect(waiting.recvGroup()).rejects.toMatchObject({ code: StreamCode.NotFound });
		later.close();
		waiting.close();

		const ended = reader.recvGroup();
		expect(await settlesWithin(ended, clock)).toBe(true);
		expect(await ended).toBeUndefined();
	} else {
		// The group stream can arrive before START. The probe still owns it while the reader
		// has yet to place its time.
		const containing = groupStream(subscriber, 2n, ask.id);
		containing.write("2.0");
		await settle();
		await encodeSubscribeResponse(stream.writer, { start: answer(version, 2n, 0n, edge) }, version);
		await encodeSubscribeResponse(stream.writer, { end: new SubscribeEnd(5n) }, version);
		await stream.writer.close();
		containing.finish(4n);
		await containing.handled;
		expect(await settlesWithin(pending, clock)).toBe(true);
		expect(await readAll(await pending)).toEqual(["2.0"]);
		const ended = late.recvGroup();
		expect(await settlesWithin(ended, clock)).toBe(true);
		expect(await ended).toBeUndefined();
	}
	await fin();
	late.close();
	reader.close();
	subscriber.close();
});

// The group a probe's answer names is skipped before the copy places anyone there, whether or not any of it
// arrived, so the time is asked again and the group below places the reader. Mirrors the Rust
// `an_answer_skipped_before_it_places_is_asked_again`.
test.each([true, false])(
	"lite-07 asks a time probe answered with a skipped group again, arrived: %p",
	async (arrived) => {
		using clock = manual();
		const version = Version.DRAFT_07;
		const { subscriber, track, reader, respond, fin, subscriberFin, accept } = await subscribed(version, null, {
			start: 4n,
		});
		const edge = { position: { group: 4n, frame: 0 }, ended: true };
		const probe = async () => {
			const opening = accept();
			expect(await settlesWithin(opening, clock)).toBe(true);
			const stream = await opening;
			if (!stream) throw new Error("the reader never opened a time probe");
			expect(await stream.reader.u53()).toBe(StreamId.Subscribe);
			const ask = await Subscribe.decode(stream.reader, version);
			expect(ask.ranges).toMatchObject([{ start: { time: 3n }, end: { time: 3n } }]);
			return { stream, id: ask.id };
		};
		try {
			await respond({ start: answer(version, 4n, 0n, edge) });
			const last = groupStream(subscriber, 4n);
			last.finish();
			await last.handled;
			await respond({ end: new SubscribeEnd(5n) });
			expect(await settlesWithin(subscriberFin(), clock)).toBe(true);

			const waiting = track.subscribe({ ranges: [{ start: 3n, end: 3n }] });
			const first = await probe();
			if (arrived) {
				const retracted = groupStream(subscriber, 2n, first.id);
				retracted.write("2.0");
				await settle();
			}
			await encodeSubscribeResponse(first.stream.writer, { start: answer(version, 2n, 0n, edge) }, version);
			await encodeSubscribeResponse(
				first.stream.writer,
				{ skip: new SubscribeSkip({ start: 2n, end: 3n }) },
				version,
			);

			const again = await probe();
			await encodeSubscribeResponse(again.stream.writer, { start: answer(version, 1n, 0n, edge) }, version);
			const below = groupStream(subscriber, 1n, again.id);
			below.write("1.0");
			below.finish(4n);
			await below.handled;
			expect(await readAll(await waiting.recvGroup())).toEqual(["1.0"]);
			waiting.close();
			await fin();
		} finally {
			reader.close();
			subscriber.close();
		}
	},
);

// With no room left for another skip, one above the group a probe's answer names casts doubt on it, so the time
// is asked again. The same answer then stands until that group is skipped too, which has it asked once more,
// and the group below places the reader. Mirrors the Rust `a_doubted_answer_skipped_later_is_asked_again`.
test("lite-07 asks a time probe it doubted before again once its group is skipped too", async () => {
	using clock = manual();
	const version = Version.DRAFT_07;
	const { subscriber, track, reader, respond, fin, subscriberFin, accept } = await subscribed(version, null, {
		start: 4n,
	});
	const edge = { position: { group: 40_000n, frame: 0 }, ended: true };
	const skip = (key: bigint) => ({ skip: new SubscribeSkip({ start: key, end: key + 1n }) });
	const probe = async () => {
		const opening = accept();
		expect(await settlesWithin(opening, clock)).toBe(true);
		const stream = await opening;
		if (!stream) throw new Error("the reader never opened a time probe");
		expect(await stream.reader.u53()).toBe(StreamId.Subscribe);
		const ask = await Subscribe.decode(stream.reader, version);
		expect(ask.ranges).toMatchObject([{ start: { time: 3n }, end: { time: 3n } }]);
		return { id: ask.id, say: (resp: SubscribeResponse) => encodeSubscribeResponse(stream.writer, resp, version) };
	};
	try {
		await respond({ start: answer(version, 40_000n, 0n, edge) });
		for (let i = 0n; i <= 1_024n; i++) await respond(skip(10_000n + 2n * i));
		const last = groupStream(subscriber, 40_000n);
		last.finish();
		await last.handled;
		await respond({ end: new SubscribeEnd(40_001n) });
		expect(await settlesWithin(subscriberFin(), clock)).toBe(true);

		const waiting = track.subscribe({ ranges: [{ start: 3n, end: 3n }] });
		const first = await probe();
		await first.say(skip(5n));
		await first.say({ start: answer(version, 2n, 0n, edge) });
		const second = await probe();
		await second.say({ start: answer(version, 2n, 0n, edge) });
		await settle();
		await second.say(skip(2n));
		const third = await probe();
		await third.say({ start: answer(version, 1n, 0n, edge) });
		const below = groupStream(subscriber, 1n, third.id);
		below.write("1.0");
		below.finish(4n);
		await below.handled;
		expect(await readAll(await waiting.recvGroup())).toEqual(["1.0"]);
		waiting.close();
		await fin();
	} finally {
		reader.close();
		subscriber.close();
	}
});

test("lite-07 a delivered containing group wins over a time probe refusal", async () => {
	using clock = manual();
	const version = Version.DRAFT_07;
	const { subscriber, track, reader, respond, fin, subscriberFin, accept } = await subscribed(version, null, {
		start: 4n,
	});
	try {
		const edge = { position: { group: 4n, frame: 0 }, ended: true };
		await respond({ start: answer(version, 4n, 0n, edge) });
		const last = groupStream(subscriber, 4n);
		last.finish();
		await last.handled;
		await respond({ end: new SubscribeEnd(5n) });
		expect(await settlesWithin(subscriberFin(), clock)).toBe(true);

		const probe = async (time: bigint) => {
			const waiting = track.subscribe({ ranges: [{ start: time, end: time }] });
			const opening = accept();
			expect(await settlesWithin(opening, clock)).toBe(true);
			const stream = await opening;
			if (!stream) throw new Error("the reader never opened a time probe");
			expect(await stream.reader.u53()).toBe(StreamId.Subscribe);
			const ask = await Subscribe.decode(stream.reader, version);
			expect(ask.ranges?.map((range) => range.start)).toEqual([{ time }]);
			return { waiting, stream, id: ask.id };
		};
		const refused = await probe(3n);
		const recovery = await probe(2n);
		await encodeSubscribeResponse(recovery.stream.writer, { start: answer(version, 2n, 0n, edge) }, version);
		await encodeSubscribeResponse(recovery.stream.writer, { end: new SubscribeEnd(5n) }, version);
		await recovery.stream.writer.close();
		const containing = groupStream(subscriber, 2n, recovery.id);
		containing.write("2.0");
		containing.finish(4n);
		await containing.handled;
		expect(await readAll(await recovery.waiting.recvGroup())).toEqual(["2.0"]);

		// The reader for time 3 has yet to poll since the group covering [2, 4) arrived.
		refused.stream.writer.reset(new StreamError(StreamCode.NotFound));
		await settle();
		expect(await readAll(await refused.waiting.recvGroup())).toEqual(["2.0"]);
		expect(await refused.waiting.recvGroup()).toBeUndefined();
		await fin();
	} finally {
		reader.close();
		subscriber.close();
	}
});

test("lite-07 a late bounded time reader ends on an empty track without START", async () => {
	using clock = manual();
	const version = Version.DRAFT_07;
	const { subscriber, track, reader, respond, fin, subscriberFin, accept } = await subscribed(version);
	try {
		await respond({ end: new SubscribeEnd(0n) });
		expect(await settlesWithin(subscriberFin(), clock)).toBe(true);

		// Attach after the subscriber's FIN, while the original publisher half is still open.
		const late = track.subscribe({ ranges: [{ start: 3n, end: 3n }] });
		const pending = late.recvGroup();
		expect(await settlesWithin(accept(), clock)).toBe(false);
		await fin();
		expect(await settlesWithin(pending, clock)).toBe(true);
		expect(await pending).toBeUndefined();
		expect(await late.closed).toBeNull();
		expect(hooks.subscriberEnd(late)).toEqual({ group: 0n, frame: 0 });
		late.close();
	} finally {
		reader.close();
		subscriber.close();
	}
});

for (const mode of ["asked after FIN", "already open", "open across a reset"] as const) {
	test(`lite-07 settles a dropped range without grace with recovery ${mode}`, async () => {
		using clock = manual();
		const version = Version.DRAFT_07;
		const { subscriber, reader, respond, fin, reset, subscriberFin, accept } = await subscribed(
			version,
			Duration.millis(60_000),
			{ start: 0n },
		);
		const edge = { position: { group: 1n, frame: 0 }, ended: true };
		await respond({ start: answer(version, 0n, 0n, edge) });
		await respond({ end: new SubscribeEnd(2n) });
		await respond({ drop: new SubscribeDrop({ start: 1n, end: 2n }) });

		// Keep an earlier key unaccounted for until the early recovery opens.
		const receive = async () => {
			const group = reader.recvGroup();
			const stream = await accept();
			if (!stream) throw new Error("the reader never opened a recovery");
			expect(await stream.reader.u53()).toBe(StreamId.Subscribe);
			const ask = await Subscribe.decode(stream.reader, version);
			expect(ask.ranges).toHaveLength(1);
			expect(ask.ranges?.[0].start).toEqual({ absolute: 1n, frame: 0 });
			expect(ask.ranges?.[0].end).toEqual({ absolute: 2n, frame: 0 });
			return { group, stream, id: ask.id };
		};
		const running = mode !== "asked after FIN" ? await receive() : undefined;
		await respond({ skip: new SubscribeSkip({ start: 0n, end: 1n }) });
		expect(await settlesWithin(subscriberFin(), clock, Duration.ZERO)).toBe(true);
		if (mode === "open across a reset") reset(new StreamError(StreamCode.Cancel));
		else await fin();
		await settle();

		const recovery = running ?? (await receive());
		await encodeSubscribeResponse(recovery.stream.writer, { start: answer(version, 1n, 0n, edge) }, version);
		await encodeSubscribeResponse(recovery.stream.writer, { end: new SubscribeEnd(2n) }, version);
		await recovery.stream.writer.close();
		const last = groupStream(subscriber, 1n, recovery.id);
		last.write("1.0");
		last.finish();
		await last.handled;
		expect(await readAll(await recovery.group)).toEqual(["1.0"]);
		expect(await reader.recvGroup()).toBeUndefined();
		expect(hooks.subscriberEnd(reader)).toEqual({ group: 2n, frame: 0 });
		reader.close();
		subscriber.close();
	});
}

for (const started of [false, true]) {
	test(`a bare FIN ${started ? "after SUBSCRIBE_START" : "without responses"} aborts the track`, async () => {
		const { reader, respond, fin } = await subscribed(Version.DRAFT_05);
		if (started) await respond({ start: answer(Version.DRAFT_05, 0n) });
		await fin();
		expect(await reader.closed).toBeInstanceOf(ProtocolViolation);
		await expect(reader.recvGroup()).rejects.toThrow(ProtocolViolation);
	});
}

test("a subscribe stream reset preserves the publisher's failure", async () => {
	const { reader, reset } = await subscribed(Version.DRAFT_05);
	reset(new StreamError(StreamCode.NotFound));
	const closed = await reader.closed;
	expect(closed).toBeInstanceOf(StreamError);
	expect((closed as StreamError).code).toBe(StreamCode.NotFound);
	await expect(reader.recvGroup()).rejects.toThrow(StreamError);
});

test("lite-07 FIN waits for the skipped and reset final range to settle", async () => {
	const { subscriber, reader, respond, fin, subscriberFin } = await subscribed(
		Version.DRAFT_07,
		Duration.millis(60_000),
	);
	await respond({ start: answer(Version.DRAFT_07, 0n) });
	const first = groupStream(subscriber, 0n);
	first.finish();
	await first.handled;
	const last = groupStream(subscriber, 2n);
	last.write("tail");
	await respond({ end: new SubscribeEnd(3n) });
	await respond({ skip: new SubscribeSkip({ start: 1n, end: 2n }) });
	await fin();
	let finished = false;
	const ack = subscriberFin().then(() => {
		finished = true;
	});
	// Wait for SUBSCRIBE_END to be decoded without advancing any timers.
	while (hooks.subscriberEnd(reader)?.group !== 3n) await Promise.resolve();
	expect(finished).toBe(false);
	last.reset();
	await last.handled;
	await ack;
	expect(finished).toBe(true);
	expect(await reader.closed).toBeNull();
});

test("draft-07's SUBSCRIBE_START says the largest before any group arrives", async () => {
	const { reader, respond } = await subscribed(Version.DRAFT_07);
	await respond({ start: answer(Version.DRAFT_07, 4n, 0n, { position: { group: 4n, frame: 2 }, ended: false }) });
	expect(await reader.largest()).toEqual({ group: 4n, frame: 2 });
	reader.close();
});

// A publisher opens one stream per group on a subscription, so a second is refused rather than
// waiting on the first, which goes on. Mirrors the Rust `a_second_stream_for_a_carried_group_is_refused`.
test.each([Version.DRAFT_05, Version.DRAFT_06, Version.DRAFT_07])(
	"%p: a second stream for a group its subscription carries is refused",
	async (version) => {
		const { subscriber, reader, respond } = await subscribed(version);
		await respond({ start: answer(version, 0n) });
		const first = groupStream(subscriber, 0n);
		first.write("0.0");
		await settle();
		for (let i = 0; i < 4; i++) {
			const again = groupStream(subscriber, 0n);
			// Refused, unread, while the first is still open.
			await again.handled;
		}
		first.write("0.1");
		first.finish();
		await first.handled;
		expect(await readAll(await reader.recvGroup())).toEqual(["0.0", "0.1"]);
		reader.close();
		subscriber.close();
	},
);

// A group whose stream arrived after its verdict takes the verdict back, so the publisher giving
// it up again is news. Before lite-07, where such a stream is still read.
test("lite-06 a verdict counts again once the group arrived", async () => {
	const { subscriber, reader, respond } = await subscribed(Version.DRAFT_06, GRACE, { start: 0n });
	await respond({ start: answer(Version.DRAFT_06, 0n) });
	const drop = { drop: new SubscribeDrop({ start: 0n, end: 3n }) };
	await respond(drop);
	await settle();
	expect(hooks.nextSettledDrop(reader, 0n, 3n)).toMatchObject({ start: 0n, end: 3n });
	const group = groupStream(subscriber, 1n);
	group.write("1.0");
	await settle();
	expect(hooks.nextSettledDrop(reader, 1n, 2n)).toBeUndefined();
	await respond(drop);
	await settle();
	group.reset();
	await group.handled;
	await settle();
	expect(hooks.nextSettledDrop(reader, 1n, 2n)).toMatchObject({ start: 1n, end: 2n });
	reader.close();
	subscriber.close();
});
