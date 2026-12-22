import { expect, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { fromTransport, ProtocolViolation, StreamCode, type StreamError } from "../error.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair, textFrame } from "../mock.ts";
import { Producer } from "../origin.ts";
import * as Path from "../path.ts";
import { sendOrder } from "../priority.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { Timescale, Timestamp } from "../time.ts";
import type * as track from "../track.ts";
import { wireOf } from "../wire.ts";
import { Connection } from "./connection.ts";
import { Fetch } from "./fetch.ts";
import { StreamId } from "./stream.ts";
import { Subscribe } from "./subscribe.ts";
import { ALPN_05, ALPN_06, Version } from "./version.ts";

const manual = useManualClock();

async function encode(version: Version, fetch: Fetch): Promise<Uint8Array> {
	const written: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({ write: (chunk) => void written.push(new Uint8Array(chunk)) }),
		version,
	);
	await fetch.encode(writer, version);
	writer.close();
	await writer.closed;
	return new Uint8Array(written.flatMap((chunk) => [...chunk]));
}

function decode(version: Version, bytes: Uint8Array): Promise<Fetch> {
	return Fetch.decode(new Reader(undefined, bytes, version), version);
}

function request(group: bigint, startFrame = 0, endFrame?: number): Fetch {
	return new Fetch({ broadcast: Path.from("room"), track: "video", priority: 0, group, startFrame, endFrame });
}

// The exact bytes a released lite-05/06 subscriber sends, matching the Rust decoder's test.
test("Fetch decodes the released lite-05 and lite-06 bytes", async () => {
	// Size, broadcast "room", track "video", priority byte 3, group 7.
	const body = [4, ...new TextEncoder().encode("room"), 5, ...new TextEncoder().encode("video"), 3, 7];
	const lite05 = new Uint8Array([body.length, ...body]);
	const got = await decode(Version.DRAFT_05, lite05);
	expect(got.broadcast).toBe(Path.from("room"));
	expect(got.track).toBe("video");
	expect([got.group, got.startFrame, got.endFrame]).toEqual([7n, 0, undefined]);
	expect(await encode(Version.DRAFT_05, got)).toEqual(lite05);

	// Lite-06 adds the start frame and the end frame plus one (0 for none).
	const lite06 = new Uint8Array([body.length + 2, ...body, 2, 7]);
	const sliced = await decode(Version.DRAFT_06, lite06);
	expect([sliced.startFrame, sliced.endFrame]).toEqual([2, 6]);
	expect(await encode(Version.DRAFT_06, sliced)).toEqual(lite06);
});

test("Fetch refuses a range that ends before it starts", async () => {
	const bytes = await encode(Version.DRAFT_06, request(0n, 2));
	// Rewrite the end frame (its wire value is the end plus one) to 1, below the start.
	bytes[bytes.length - 1] = 2;
	await expect(decode(Version.DRAFT_06, bytes)).rejects.toBeInstanceOf(ProtocolViolation);
});

test("Fetch exists only on lite-05 and lite-06", async () => {
	await expect(encode(Version.DRAFT_05, request(0n, 2))).rejects.toThrow();
	const bytes = await encode(Version.DRAFT_06, request(0n));
	for (const version of [Version.DRAFT_04, Version.DRAFT_07]) {
		await expect(encode(version, request(0n))).rejects.toThrow();
		await expect(decode(version, bytes)).rejects.toThrow();
	}
});

const LEGACY = [
	[ALPN_05, Version.DRAFT_05],
	[ALPN_06, Version.DRAFT_06],
] as const;

/** A lite-05/06 session serving `origin`, and a raw FETCH stream opened on it. */
async function serve(alpn: string, version: Version, origin: Producer, fetch: Fetch) {
	const pair = createMockTransportPair(alpn);
	const server = new Connection({
		url: new URL("https://relay.example/"),
		quic: pair.server,
		version,
		publish: origin.consume(),
	});
	const client = new Connection({ url: new URL("https://relay.example/"), quic: pair.client, version });
	const stream = await Stream.open(pair.client, { version });
	await stream.writer.u53(StreamId.Fetch);
	await fetch.encode(stream.writer, version);
	return {
		pair,
		stream,
		close() {
			client.abort();
			server.abort();
		},
	};
}

/** The reply's frames as `[delta, payload]` once it FINs, or the reset that ended it. */
async function reply(stream: Stream): Promise<[bigint, string][] | StreamError> {
	const frames: [bigint, string][] = [];
	try {
		while (!(await stream.reader.done())) {
			const zigzag = await stream.reader.u62();
			const delta = (zigzag >> 1n) ^ -(zigzag & 1n);
			const size = await stream.reader.u53();
			frames.push([delta, new TextDecoder().decode(await stream.reader.read(size))]);
		}
		return frames;
	} catch (err) {
		return fromTransport(err) as StreamError;
	}
}

// A broadcast `room` with a finished `video` group 0 of `count` frames, each named by its index,
// 10ms apart.
function cached(count: number): { origin: Producer; producer: track.Producer } {
	const origin = new Producer();
	const route = origin.route(Path.from("room"));
	const producer = defined(route.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const group = hooks.appendNext(producer);
	for (let frame = 0; frame < count; frame++)
		group.writeFrame(textFrame(`${frame}`, Timestamp.fromMillis(frame * 10)));
	group.finish();
	return { origin, producer };
}

for (const [alpn, version] of LEGACY) {
	test(`a released subscriber fetches a cached group whole: ${alpn}`, async () => {
		const { origin } = cached(3);
		const fetch = await serve(alpn, version, origin, request(0n));
		try {
			expect(await reply(fetch.stream)).toEqual([
				[0n, "0"],
				[10n, "1"],
				[10n, "2"],
			]);
		} finally {
			fetch.close();
			origin.close();
		}
	});

	test(`a fetch of a group that can never exist resets with NotFound: ${alpn}`, async () => {
		const { origin, producer } = cached(1);
		producer.finish();
		const fetch = await serve(alpn, version, origin, request(7n));
		try {
			expect(await reply(fetch.stream)).toMatchObject({ code: StreamCode.NotFound });
		} finally {
			fetch.close();
			origin.close();
		}
	});

	// A send order only schedules the local end, so the subscriber's FETCH stream ranks its own
	// request; without this the response competes with the group streams at the default order.
	test(`the fetch response ranks the publisher's own writes: ${alpn}`, async () => {
		const { origin } = cached(1);
		const ranked = spyOn(Writer.prototype, "setPriority");
		const fetch = await serve(alpn, version, origin, new Fetch({ ...request(0n), priority: 3 }));
		try {
			expect(await reply(fetch.stream)).toEqual([[0n, "0"]]);
			expect(ranked).toHaveBeenCalledWith(sendOrder({ priority: 3 }));
		} finally {
			ranked.mockRestore();
			fetch.close();
			origin.close();
		}
	});

	// A group the cache lacks is filled from the request handler, from frame 0, and sliced here.
	test(`a fetch is served from the track's request handler: ${alpn}`, async () => {
		const origin = new Producer();
		const route = origin.route(Path.from("room"));
		const producer = defined(route.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		const requests = producer.requests();
		const live = hooks.createEmpty(producer, 90n);
		live.writeFrame(textFrame("live", Timestamp.fromMillis(90)));
		live.finish();
		const [start, end] = version === Version.DRAFT_06 ? [1, 2] : [0, undefined];
		const fetch = await serve(alpn, version, origin, request(4n, start, end));
		try {
			const fill = defined(await requests.requestedFill());
			expect(fill.wanted()).toBe(4n);
			expect(fill.frameStart(4n)).toBe(0);
			const group = defined(fill.accept(4n));
			for (let frame = 0; frame < 4; frame++)
				group.writeFrame(textFrame(`${frame}`, Timestamp.fromMillis(4 + frame)));
			group.finish();
			fill.close();
			const want = version === Version.DRAFT_06 ? ["1", "2"] : ["0", "1", "2", "3"];
			const got = await reply(fetch.stream);
			expect(Array.isArray(got) ? got.map(([, payload]) => payload) : got).toEqual(want);
		} finally {
			fetch.close();
			requests.close();
			origin.close();
		}
	});
}

test("lite-06 frame bounds serve exactly the requested slice", async () => {
	const { origin } = cached(5);
	try {
		for (const [start, end, want] of [
			[1, 2, ["1", "2"]],
			[3, undefined, ["3", "4"]],
			[4, 4, ["4"]],
			[2, 9, ["2", "3", "4"]],
		] as const) {
			const fetch = await serve(ALPN_06, Version.DRAFT_06, origin, request(0n, start, end));
			try {
				const got = await reply(fetch.stream);
				if (!Array.isArray(got)) throw got;
				expect(got.map(([, payload]) => payload)).toEqual([...want]);
				// The first delta counts from 0.
				expect(got[0]?.[0]).toBe(BigInt(start * 10));
			} finally {
				fetch.close();
			}
		}
	} finally {
		origin.close();
	}
});

// A timed track's frames go out with their own timestamps rather than this hop's send time.
test("lite draft-06: a timed track's fetched frames carry their own timestamp", async () => {
	const origin = new Producer();
	const route = origin.route(Path.from("room"));
	const producer = defined(route.broadcast.createTrack("video", { timescale: Timescale.MICRO, maxAge: null }));
	const group = hooks.appendNext(producer);
	group.writeFrame(textFrame("hello", Timestamp.fromMillis(36_000_000)));
	group.finish();
	const fetch = await serve(ALPN_06, Version.DRAFT_06, origin, request(group.start));
	try {
		// The first frame's delta is against 0, in the microseconds TRACK_INFO declares.
		expect(await reply(fetch.stream)).toEqual([[36_000_000_000n, "hello"]]);
	} finally {
		fetch.close();
		origin.close();
	}
});

// A group the track's max age gives up on partway resets as too old: a FIN would tell the
// requester the prefix it got is the whole group.
test("an expired fetch resets rather than finishing", async () => {
	using clock = manual();
	const origin = new Producer();
	const route = origin.route(Path.from("room"));
	const producer = defined(
		route.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: Duration.millis(500) }),
	);
	const open = hooks.appendNext(producer);
	open.writeFrame(textFrame("a", Timestamp.fromMillis(0)));
	const fetch = await serve(ALPN_06, Version.DRAFT_06, origin, request(open.start));
	try {
		const replied = reply(fetch.stream);
		await clock.advance(Duration.ZERO);
		// The track runs a full second past the group's successor.
		for (const ms of [1000, 2000]) {
			const group = hooks.appendNext(producer);
			group.writeFrame(textFrame("x", Timestamp.fromMillis(ms)));
			group.finish();
		}
		await clock.advance(Duration.millis(2000));
		expect(await replied).toMatchObject({ code: StreamCode.Old });
	} finally {
		fetch.close();
		origin.close();
	}
});

// Through a relay whose upstream speaks lite-06, a group the relay has not cached is asked whole
// on a SUBSCRIBE of its own, which the reply then slices; part of a group, which that wire cannot
// ask, is refused rather than widened, as in Rust.
test("a relay over a lite-06 upstream serves an uncached suffix but refuses a capped slice", async () => {
	const upstream = createMockTransportPair(ALPN_06);
	const source = new Producer();
	const relay = new Producer();
	const [publisher, ingest] = await Promise.all([
		connect({ url: new URL("https://relay.example/"), transport: upstream.client, publish: source.consume() }),
		accept({ transport: upstream.server, url: new URL("https://relay.example/") }),
	]);
	const claim = relay.claim(Path.from("room"));
	void (async () => {
		for await (const request of claim.requested()) request.serve(wireOf(ingest).consume(request.path));
	})();
	const producer = defined(
		source.route(Path.from("room")).broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }),
	);
	const group = hooks.appendNext(producer);
	for (let frame = 0; frame < 4; frame++) group.writeFrame(textFrame(`${frame}`, Timestamp.fromMillis(frame)));
	group.finish();
	// The relay's SUBSCRIBEs to the publisher; a TRACK for the timescale is no history request.
	const subscribes = spyOn(Subscribe.prototype, "encode");
	try {
		const asked = () => subscribes.mock.calls.length;
		const before = asked();
		const capped = await serve(ALPN_06, Version.DRAFT_06, relay, request(group.start, 1, 2));
		try {
			expect(await reply(capped.stream)).toMatchObject({ code: StreamCode.NotFound });
			expect(asked()).toBe(before);
		} finally {
			capped.close();
		}
		const suffix = await serve(ALPN_06, Version.DRAFT_06, relay, request(group.start, 1));
		try {
			const got = await reply(suffix.stream);
			expect(Array.isArray(got) ? got.map(([, payload]) => payload) : got).toEqual(["1", "2", "3"]);
			expect(asked()).toBeGreaterThan(before);
		} finally {
			suffix.close();
		}
	} finally {
		subscribes.mockRestore();
		publisher.close();
		ingest.close();
		source.close();
		relay.close();
	}
});
