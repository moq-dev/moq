import { afterEach, expect, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { DEFAULT_EXPIRY } from "../cache.ts";
import { useManualClock } from "../clock.test-util.ts";
import { StreamCode } from "../error.ts";
import { randomHop } from "../hop.ts";
import { createMockTransportPair } from "../mock.ts";
import * as Path from "../path.ts";
import { Front } from "../resume.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale } from "../time.ts";
import type * as track from "../track.ts";
import { LIMITS } from "../util/limits.ts";
import { Group } from "./group.ts";
import { StreamId } from "./stream.ts";
import {
	encodeSubscribeResponse,
	Subscribe,
	SubscribeEnd,
	type SubscribeResponse,
	SubscribeSkip,
	SubscribeStart,
} from "./subscribe.ts";
import { Subscriber } from "./subscriber.ts";
import { TrackInfo, Track as TrackMessage } from "./track.ts";
import { ALPN_07, Version } from "./version.ts";

// Registered before the clock, so it runs while the clock is still installed.
const cleanups: (() => void)[] = [];
afterEach(() => {
	for (const cleanup of cleanups.splice(0)) cleanup();
});

const manual = useManualClock();

const version = Version.DRAFT_07;

// Stands in for `MAX_PROVEN_RUNS`, which `../proofs.test.ts` checks, so a few skips reach it.
const CAP = 256;
// The most runs one feed leaves, a quarter of the cap as `MAX_RUNS` is.
const RUNS = CAP / 4;

const settle = async () => {
	for (let i = 0; i < 5; i++) await new Promise<void>((resolve) => setImmediate(resolve));
};

interface Feed {
	id: bigint;
	respond: (responses: SubscribeResponse[]) => Promise<void>;
}

/** A subscriber whose only route's publisher the test plays by hand, and a front reading through it. */
function session() {
	const pair = createMockTransportPair(ALPN_07);
	const subscriber = new Subscriber(pair.client, version, randomHop(), undefined, undefined, undefined, undefined, {
		...LIMITS,
		provenRuns: CAP,
	});
	const front = new Front();
	const source = subscriber.consume(Path.from("room"));
	front.serve(source);
	cleanups.push(() => {
		front.consumer.close();
		subscriber.close();
	});
	// Every SUBSCRIBE the publisher was sent, by track.
	const feeds = new Map<string, Feed[]>();
	const accept = async (stream: Stream) => {
		if ((await stream.reader.u53()) === StreamId.Track) {
			await TrackMessage.decode(stream.reader, version);
			await new TrackInfo({ maxAge: 60_000, timescale: Timescale.MILLI }).encode(stream.writer, version);
			stream.close();
			return;
		}
		const msg = await Subscribe.decode(stream.reader, version);
		const respond = async (responses: SubscribeResponse[]) =>
			stream.writer.write(
				await Writer.collect(version, async (w) => {
					for (const response of responses) await encodeSubscribeResponse(w, response, version);
				}),
			);
		feeds.set(msg.track, [...(feeds.get(msg.track) ?? []), { id: msg.id, respond }]);
	};
	void (async () => {
		for (;;) {
			const stream = await Stream.accept(pair.server, version);
			if (!stream) return;
			void accept(stream).catch(() => {});
		}
	})().catch(() => {});

	return {
		feeds: (name: string) => feeds.get(name) ?? [],
		/** Read `name` from its oldest group, whose first feed starts at group 0. */
		read: async (name: string) => {
			const reader = front.consumer.track(name).subscribe(withMax({ delay: { max: null }, ranges: [{}] }));
			await settle();
			await feeds.get(name)?.[0].respond([start()]);
			await settle();
			return reader;
		},
		/** A reader of the copy itself, which no front resumes. */
		direct: (name: string, end: bigint) =>
			source.track(name).subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n, end }] })),
		/** Another reader of `name`, from group `start` through `end`. */
		late: (name: string, start: bigint, end: bigint) =>
			front.consumer.track(name).subscribe(withMax({ delay: { max: null }, ranges: [{ start, end }] })),
		group: async (feed: Feed, key: bigint) => {
			const body = new ReadableStream<Uint8Array>({
				start: (c) => {
					// A one-byte frame at the group's start, then the group's end.
					c.enqueue(new Uint8Array([2, 0x78, 0, 1]));
					c.close();
				},
			});
			await subscriber.runGroup(new Group({ subscribe: feed.id, key }), new Reader(body, undefined, version));
		},
	};
}

const start = (): SubscribeResponse => ({ start: new SubscribeStart({ id: 0n, start: 0n, largest: "empty" }) });

/** `count` skips from `from`, each leaving a gap below it. */
const gaps = (from: number, count: number): SubscribeResponse[] =>
	Array.from({ length: count }, (_, i) => {
		const key = BigInt(from + 2 * i);
		return { skip: new SubscribeSkip({ start: key, end: key + 1n }) };
	});

const next = async (reader: track.Subscriber) => (await reader.recvGroup())?.start;

// Enough tracks filling their tails to be over the cap between them.
const TRACKS = ["a", "b", "c", "d", "e"];

async function fragment(delivered: boolean) {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	cleanups.push(() => warn.mockRestore());
	const [hostile, other] = [session(), session()];
	const elsewhere = await other.read("a");
	const readers = new Map<string, track.Subscriber>();
	for (const name of TRACKS) readers.set(name, await hostile.read(name));
	const costly = readers.get("a") as track.Subscriber;
	if (delivered) {
		await hostile.group(hostile.feeds("a")[0], 0n);
		expect(await next(costly)).toBe(0n);
	}
	await other.feeds("a")[0].respond(gaps(2, RUNS - 1));
	for (const name of TRACKS) await hostile.feeds(name)[0].respond(gaps(2, name === "a" ? RUNS - 1 : RUNS - 8));
	const waiting = next(costly);
	waiting.catch(() => {});
	await settle();
	// Only the costliest ended, in this session alone.
	for (const name of TRACKS.slice(1)) {
		expect(hostile.feeds(name)).toHaveLength(1);
		expect(readers.get(name)?.closed.peek()).toBeUndefined();
	}
	expect(other.feeds("a")).toHaveLength(1);
	expect(elsewhere.closed.peek()).toBeUndefined();
	return { hostile, costly, waiting };
}

test("a subscription ended over the session's cap resumes on the same route", async () => {
	const { hostile, costly, waiting } = await fragment(true);
	expect(hostile.feeds("a")).toHaveLength(2);
	expect(costly.closed.peek()).toBeUndefined();

	// The fresh one proves the track again: what was still owed arrives, and nothing twice.
	const feed = hostile.feeds("a")[1];
	await feed.respond([start()]);
	await hostile.group(feed, 1n);
	expect(await waiting).toBe(1n);
	await settle();
	expect(hostile.feeds("a")).toHaveLength(2);
});

test("a subscription ended before it delivered anything ends the track instead of looping", async () => {
	const { hostile, waiting } = await fragment(false);
	await expect(waiting).rejects.toMatchObject({ code: StreamCode.Cancel });
	await settle();
	expect(hostile.feeds("a")).toHaveLength(1);
});

// A copy holding none of its history but the last group, which `late` readers ask for again on a
// recovery the publisher answers with every even group, over the session's cap.
async function recover(finished: boolean) {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	cleanups.push(() => warn.mockRestore());
	const hostile = session();
	const reader = await hostile.read("a");
	const [live] = hostile.feeds("a");
	// Others fill the session to just under the cap, each with fewer runs than the recovery comes to.
	const GAPS = 28;
	for (let i = 0; i < Math.floor(CAP / GAPS) - 1; i++) {
		await hostile.read(`other${i}`);
		await hostile.feeds(`other${i}`)[0].respond(gaps(2, GAPS + 1));
	}
	const history = BigInt(3 * GAPS);
	for (let key = 0n; key <= history; key++) {
		await hostile.group(live, key);
		expect(await next(reader)).toBe(key);
	}
	if (finished) {
		await live.respond([{ end: new SubscribeEnd(history + 1n) }]);
		await settle();
	}
	// The cache lets go of all but the last group, which the live feed never sends again.
	await manual().advance(DEFAULT_EXPIRY.add(Duration.secs(10)));

	const collect = async (late: track.Subscriber) => {
		const seen = new Set<bigint>();
		while (seen.size < Number(history)) {
			const key = await next(late);
			if (key === undefined) break;
			seen.add(key);
		}
		return seen;
	};
	const late = collect(hostile.late("a", 0n, history - 1n));
	const direct = collect(hostile.direct("a", history - 1n));
	direct.catch(() => {});
	await settle();
	expect(hostile.feeds("a")).toHaveLength(2);
	const recovery = hostile.feeds("a")[1];
	await recovery.respond([start()]);
	for (let key = 0n; key < history && hostile.feeds("a").length === 2; key += 2n) {
		await hostile.group(recovery, key);
		if (key % 32n === 0n) await settle();
	}
	await settle();
	expect(warn.mock.calls).toEqual([
		["subscribe ended: broadcast=room track=a error=subscription holds too many runs to prove"],
	]);
	return { hostile, history, late, direct };
}

for (const finished of [false, true]) {
	test(`a recovery over the session's cap ends its ${finished ? "finished " : ""}copy, whose readers resume`, async () => {
		const { hostile, history, late, direct } = await recover(finished);
		// A reader nothing resumes is told, even once the track's end settled.
		await expect(direct).rejects.toMatchObject({ code: StreamCode.Cancel });

		// Whatever is asked next gets every group asked for: none was passed over.
		expect(hostile.feeds("a").length).toBeGreaterThan(2);
		for (let at = 2; at < hostile.feeds("a").length; at++) {
			const feed = hostile.feeds("a")[at];
			await feed.respond([start()]);
			for (let key = 0n; key < history; key++) await hostile.group(feed, key);
			await settle();
		}
		expect((await late).size).toBe(Number(history));
	});
}
