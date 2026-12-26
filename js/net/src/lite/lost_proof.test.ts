import { expect, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { useManualClock } from "../clock.test-util.ts";
import { StreamCode, StreamError, toTransport } from "../error.ts";
import type { Consumer as GroupConsumer } from "../group.ts";
import { randomHop } from "../hop.ts";
import { MAX_RUNS } from "../ledger.ts";
import { createMockTransportPair, frameText, settlesWithin } from "../mock.ts";
import * as Path from "../path.ts";
import { Front } from "../resume.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale } from "../time.ts";
import { Group as GroupMessage } from "./group.ts";
import { StreamId } from "./stream.ts";
import {
	encodeSubscribeResponse,
	Subscribe,
	SubscribeDrop,
	SubscribeEnd,
	type SubscribeResponse,
	SubscribeSkip,
	SubscribeStart,
} from "./subscribe.ts";
import { Subscriber } from "./subscriber.ts";
import { TrackInfo, Track as TrackMessage } from "./track.ts";
import { ALPN_07, Version } from "./version.ts";

// A lite-07 subscription whose tail forgot which groups it accounted for ends its copy, which says
// nothing against the route: the only route there is gets asked again, but not forever. Mirrors
// rs/moq-net/tests/integration/lost_proof.rs.

const manual = useManualClock();
const version = Version.DRAFT_07;

// The track's groups past group 0, all outside what the reader asks, and its end.
const FAR = 100n;
const END = FAR + 2n * BigInt(MAX_RUNS + 8);

/** What the publisher sends of group 0: all of it, only its head before a reset, or nothing. */
type Sends = "whole" | "head" | "nothing";

/**
 * A front whose only route is a lite-07 session, over a finished track, whose publisher the test
 * plays by hand. The first `losses` subscriptions name more separate runs past the reader's groups
 * than a tail holds, so each loses the proof for what it owes; any later one says nothing but group 0
 * was ever produced.
 */
function route(sends: Sends, losses: number) {
	const pair = createMockTransportPair(ALPN_07);
	const subscriber = new Subscriber(pair.client, version, randomHop());
	const front = new Front();
	front.serve(subscriber.consume(Path.from("room")));
	let subscribed = 0;

	const subscribe = async (stream: Stream) => {
		const ask = await Subscribe.decode(stream.reader, version);
		// The rest of a cut group has no route: only the retried subscriptions are answered.
		if (ask.ranges?.some((range) => range.start !== undefined && "absolute" in range.start)) {
			stream.writer.reset(new StreamError(StreamCode.Unroutable));
			return;
		}
		const lost = subscribed++ < losses;

		if (sends !== "nothing") {
			let body!: ReadableStreamDefaultController<Uint8Array>;
			const readable = new ReadableStream<Uint8Array>({ start: (controller) => (body = controller) });
			const handled = subscriber.runGroup(
				new GroupMessage({ subscribe: ask.id, key: 0n }),
				new Reader(readable, undefined, version),
			);
			// One frame: its size plus one, then its payload.
			body.enqueue(new Uint8Array([2, "x".charCodeAt(0)]));
			await settle();
			if (sends === "head") body.error(toTransport(StreamCode.Cancel, "reset"));
			else body.close();
			await handled.catch(() => {});
		}

		const largest = { position: { group: END - 1n, frame: 0 }, ended: true };
		const responses: SubscribeResponse[] = [{ start: new SubscribeStart({ id: 0n, start: 0n, largest }) }];
		if (!lost) responses.push({ skip: new SubscribeSkip({ start: 1n, end: END }) });
		else
			for (let run = FAR; run < END; run += 2n)
				responses.push({ drop: new SubscribeDrop({ start: run, end: run + 1n }) });
		responses.push({ end: new SubscribeEnd(END) });
		// Written whole, so the reader takes no turn per response.
		const chunks: Uint8Array[] = [];
		const buffer = new Writer(new WritableStream({ write: (chunk) => void chunks.push(chunk.slice()) }), version);
		for (const response of responses) await encodeSubscribeResponse(buffer, response, version);
		await stream.writer.write(new Uint8Array(await new Blob(chunks as BlobPart[]).arrayBuffer()));
		stream.writer.close();
	};

	void (async () => {
		for (;;) {
			const stream = await Stream.accept(pair.server, version);
			if (!stream) return;
			if ((await stream.reader.u53()) === StreamId.Subscribe) {
				void subscribe(stream);
				continue;
			}
			await TrackMessage.decode(stream.reader, version);
			await new TrackInfo({ timescale: Timescale.MILLI }).encode(stream.writer, version);
			stream.close();
		}
	})();

	return {
		reader: front.consumer
			.track("video")
			.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n, end: 3n }] })),
		/** How many times the track was subscribed. */
		subscribed: () => subscribed,
		close() {
			front.consumer.close();
			subscriber.close();
		},
	};
}

/** Let everything the mock transport carries land. */
async function settle(): Promise<void> {
	for (let i = 0; i < 3; i++) await new Promise((resolve) => setImmediate(resolve));
}

/** Read `group` until it ends. */
async function readOn(group: GroupConsumer): Promise<void> {
	while (await group.readFrame());
}

/** Whether `work` settles once the session and the clock run on. */
async function settles(work: Promise<unknown>, clock: ReturnType<typeof manual>): Promise<boolean> {
	for (let i = 0; i < 100; i++) {
		await settle();
		if (await settlesWithin(work, clock, Duration.millis(100))) return true;
	}
	return false;
}

test("a single route that lost its proof is asked again, and the track ends", async () => {
	using _warn = spyOn(console, "warn").mockImplementation(() => {});
	using clock = manual();
	const only = route("whole", 1);
	const group = only.reader.recvGroup();
	expect(await settles(group, clock)).toBe(true);
	expect((await group)?.start).toBe(0n);

	const end = only.reader.recvGroup();
	expect(await settles(end, clock)).toBe(true);
	expect(await end).toBeUndefined();
	expect(only.subscribed()).toBeGreaterThan(1);
	only.close();
});

// Each retry replays what the last one sent, which is no progress however much it delivers.
for (const [sends, asks] of [
	["whole", 2],
	["head", 2],
	["nothing", 1],
] as const) {
	test(`a single route losing its proof every time ends the track (group ${sends})`, async () => {
		using _warn = spyOn(console, "warn").mockImplementation(() => {});
		using clock = manual();
		const only = route(sends, Number.POSITIVE_INFINITY);
		// Beside the group's own read, which waits for the rest of it.
		const reading = (async () => {
			for (;;) {
				const group = await only.reader.recvGroup();
				if (!group) return;
				void readOn(group).catch(() => {});
			}
		})();
		reading.catch(() => {});
		expect(await settles(reading, clock)).toBe(true);
		await expect(reading).rejects.toMatchObject({ code: StreamCode.Cancel });
		expect(only.subscribed()).toBe(asks);
		only.close();
	});
}

test("a read of a cut group alone ends once its route keeps losing its proof", async () => {
	using _warn = spyOn(console, "warn").mockImplementation(() => {});
	using clock = manual();
	const only = route("head", Number.POSITIVE_INFINITY);
	const received = only.reader.recvGroup();
	expect(await settles(received, clock)).toBe(true);
	const group = await received;
	if (!group) throw new Error("expected group 0");
	expect(await group.readFrame().then(frameText)).toBe("x");

	const rest = group.readFrame();
	rest.catch(() => {});
	expect(await settles(rest, clock)).toBe(true);
	await expect(rest).rejects.toBeInstanceOf(StreamError);
	expect(only.subscribed()).toBe(2);
	only.close();
});
