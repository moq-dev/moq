import { afterEach, expect, spyOn, test } from "bun:test";
import { Duration, now, yieldNow } from "@moq/clock";
import { type Allocator, audience, type Handle } from "../bandwidth.ts";
import { useManualClock } from "../clock.test-util.ts";
import { egressOf } from "../egress.ts";
import { ALPN } from "../ietf/version.ts";
import { hooks } from "../internal.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair, type MockTransport } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Writer } from "../stream.ts";
import { Timescale, Timestamp } from "../time.ts";
import { type Subscriber, Producer as TrackProducer } from "../track.ts";
import { type AcceptProps, accept as acceptSession } from "./index.ts";
import { Connection, resetShared } from "./pool.ts";

const url = new URL("https://example.com/bandwidth");

function accept(transport: WebTransport, url: URL, props: Omit<AcceptProps, "transport" | "url"> = {}) {
	return acceptSession({ transport, url, ...props });
}

async function settle() {
	await yieldNow();
}

async function waitUntil(pred: () => boolean, ms = 1000): Promise<void> {
	const deadline = now().saturatingAdd(Duration.millis(ms));
	for (;;) {
		if (pred()) return;
		if (now().gt(deadline)) throw new Error("timed out waiting for condition");
		await settle();
	}
}

/** Subscribe `track` as the connection behind `allocator` serving its peer does. */
function readThrough(track: TrackProducer, allocator: Handle): Subscriber {
	return hooks.subscribeIn(track, undefined, audience(allocator as Allocator));
}

const original = globalThis.WebTransport;

afterEach(() => {
	resetShared();
	globalThis.WebTransport = original;
});

const manual = useManualClock();

function stubTransport(stats: { estimatedSendRate?: number }): void {
	const stub = function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_06, { stats });
		void accept(pair.server, url);
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
}

test("a live reservation follows the transport's send estimate after a null sample", async () => {
	using clock = manual();
	const pair = createMockTransportPair(Lite.ALPN_06, {
		stats: { estimatedSendRate: null, smoothedRtt: 12 },
	});
	const stub = function StubWebTransport() {
		void accept(pair.server, url);
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;

	const connection = new Connection({ url });
	const track = new TrackProducer("video", { priority: 60 });
	const subscriber = track.subscribe();
	try {
		await clock.advance(Duration.ZERO);
		expect(connection.status.peek()).toBe("connected");
		const allocator = connection.allocator.peek();
		if (!allocator) throw new Error("missing allocator");
		using reservation = allocator.reserve(track.demand(), 4_000_000);
		await clock.advance(Duration.ZERO);
		expect(reservation.rate.peek()).toBeUndefined();

		pair.client.stats.estimatedSendRate = 2_000_000;
		await clock.advance(Duration.millis(100));
		expect(reservation.rate.peek()).toBe(2_000_000);

		pair.client.stats.estimatedSendRate = 650_000;
		await clock.advance(Duration.millis(100));
		expect(reservation.rate.peek()).toBe(650_000);
	} finally {
		subscriber.close();
		track.close();
		connection.close();
	}
});

test("every sender shares one budget that backs off a standing uplink queue and climbs back", async () => {
	using clock = manual();
	const pair = createMockTransportPair(Lite.ALPN_06, { stats: { estimatedSendRate: 1_000_000, smoothedRtt: 80 } });
	const stub = function StubWebTransport() {
		void accept(pair.server, url);
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;

	const connection = new Connection({ url });
	const audio = new TrackProducer("audio", { priority: 80 });
	const video = new TrackProducer("video", { priority: 60 });
	try {
		await clock.advance(Duration.ZERO);
		const allocator = connection.allocator.peek();
		if (!allocator) throw new Error("missing allocator");
		readThrough(audio, allocator);
		readThrough(video, allocator);
		using audioShare = allocator.reserve(audio.demand(), 64_000);
		using videoShare = allocator.reserve(video.demand(), 4_000_000);
		const total = () => (audioShare.peek() ?? 0) + (videoShare.peek() ?? 0);
		const run = async (ticks: number) => {
			for (let i = 0; i < ticks; i++) await clock.advance(Duration.millis(100));
		};

		await run(10);
		expect(total()).toBe(1_000_000);

		// The estimate never moves, but the round trip says 300 ms of a group in flight is queued.
		let delivered: number | undefined;
		const stream = { written: 1_000, sendOrder: 0, head: 100, delivered: async () => delivered };
		egressOf(pair.client).add(stream, { track: video.demand(), group: 1n });
		pair.client.stats.smoothedRtt = 380;
		await run(10);
		expect(total()).toBeCloseTo(700_000, -3);
		expect(audioShare.peek()).toBe(64_000);
		// What the transport reported stays raw.
		expect(connection.sample.peek()?.estimatedSendRate).toBe(1_000_000);
		// Nor does a round trip say that anything queued here should go.
		expect(videoShare.cuts.peek()).toBe(0);

		pair.client.stats.smoothedRtt = 80;
		await run(50);
		expect(total()).toBe(1_000_000);

		// Bytes that stand unacknowledged do, in the same reading that lowers the shares, for the track they are of.
		delivered = 100;
		stream.written = 200_000;
		for (let tick = 0; tick < 20 && total() === 1_000_000; tick++) await run(1);
		expect(total()).toBeLessThan(1_000_000);
		expect(videoShare.cuts.peek()).toBe(1);
		expect(audioShare.cuts.peek()).toBe(0);
	} finally {
		audio.close();
		video.close();
		connection.close();
	}
});

for (const [version, protocol] of [
	[Lite.ALPN_06, Lite.ALPN_06],
	[Lite.ALPN_07, Lite.ALPN_07],
	["moq-transport-22", ALPN.DRAFT_22],
] as const) {
	test(`a published track served over ${version} is judged by its own streams, once per keyframe across`, async () => {
		using clock = manual();
		const pair = createMockTransportPair(protocol, { stats: { estimatedSendRate: 1_000_000, smoothedRtt: 80 } });
		// The most bytes of each stream to reach the peer, as Chromium's send streams report.
		let across = 0;
		const delivered = spyOn(Writer.prototype, "delivered").mockImplementation(async function (this: Writer) {
			return Math.min(this.written, across);
		});
		const stub = function StubWebTransport() {
			void accept(pair.server, url, { consume: seen });
			return pair.client;
		};
		globalThis.WebTransport = stub as unknown as typeof WebTransport;

		const seen = new OriginProducer();
		const publish = new OriginProducer();
		const video = publish.route(Path.from("cam")).broadcast.createTrack("video", {
			priority: 60,
			timescale: Timescale.MILLI,
		});
		if (!video) throw new Error("a fresh broadcast already had the track");
		const connection = new Connection({ url, versions: [version], publish: publish.consume() });
		const watched = seen.follow(Path.from("cam"));
		const until = async (pred: () => boolean) => {
			for (let i = 0; !pred(); i++) {
				if (i === 500) throw new Error("timed out waiting for condition");
				await clock.advance(Duration.millis(1));
			}
		};
		const frame = (millis: number, bytes: number) => ({
			payload: new Uint8Array(bytes),
			timestamp: new Timestamp(millis, Timescale.MILLI),
		});
		try {
			await until(() => watched.active.peek() !== undefined && connection.allocator.peek() !== undefined);
			const reader = watched.active.peek()?.track("video").subscribe();
			void reader?.recvGroup().catch(() => {});
			const allocator = connection.allocator.peek();
			if (!allocator) throw new Error("missing allocator");
			using share = allocator.reserve(video.demand(), 4_000_000);
			await until(() => video.demand().wanted.peek());

			// A keyframe with nothing behind it is spared, however long it stands.
			const group = video.appendGroup(frame(0, 60_000));
			await clock.advance(Duration.secs(2));
			expect(share.cuts.peek()).toBe(0);
			// Once across, what stands behind it is worth giving up.
			group.writeFrame(frame(1, 60_000));
			across = 60_100;
			await clock.advance(Duration.secs(2));
			expect(share.cuts.peek()).toBe(1);

			// Its replacement is not, however far behind, until its own keyframe is across.
			group.abort();
			across = 0;
			video.appendGroup(frame(1_000, 30_000)).writeFrame(frame(1_001, 60_000));
			await clock.advance(Duration.secs(2));
			expect(share.cuts.peek()).toBe(1);
			across = 30_100;
			await clock.advance(Duration.secs(1));
			expect(share.cuts.peek()).toBe(2);
		} finally {
			connection.close();
			watched.close();
			publish.close();
			seen.close();
			delivered.mockRestore();
		}
	});
}

test("two publishers on one connection split the estimate by priority", async () => {
	stubTransport({ estimatedSendRate: 2_000_000 });

	const first = new Connection({ url });
	const second = new Connection({ url });
	try {
		await waitUntil(() => first.status.peek() === "connected");
		await waitUntil(() => second.status.peek() === "connected");

		const allocator = first.allocator.peek();
		expect(allocator).toBe(second.allocator.peek());
		if (!allocator) throw new Error("missing allocator");

		const audio = new TrackProducer("audio", { priority: 80 });
		readThrough(audio, allocator);
		const audioShare = allocator.reserve(audio.demand(), 128_000);

		const video = new TrackProducer("video", { priority: 60 });
		readThrough(video, allocator);
		const videoShare = allocator.reserve(video.demand(), 4_000_000);

		await waitUntil(() => audioShare.peek() !== undefined && videoShare.peek() !== undefined);

		expect(audioShare.peek()).toBe(128_000);
		expect(videoShare.peek()).toBe(1_872_000);
		expect((audioShare.peek() ?? 0) + (videoShare.peek() ?? 0)).toBeLessThanOrEqual(2_000_000);
	} finally {
		first.close();
		second.close();
	}
});

test("an idle track on a live connection claims nothing", async () => {
	stubTransport({ estimatedSendRate: 2_000_000 });

	const handle = new Connection({ url });
	try {
		await waitUntil(() => handle.status.peek() === "connected");
		const allocator = handle.allocator.peek();
		if (!allocator) throw new Error("missing allocator");

		const watched = new TrackProducer("watched", { priority: 60 });
		readThrough(watched, allocator);
		const watchedShare = allocator.reserve(watched.demand(), 4_000_000);

		const idle = new TrackProducer("idle", { priority: 60 });
		const idleShare = allocator.reserve(idle.demand(), 4_000_000);

		await waitUntil(() => watchedShare.peek() === 2_000_000);
		// Claims nothing from the watched track, but reads what it would get back.
		expect(idleShare.peek()).toBe(1_000_000);
	} finally {
		handle.close();
	}
});

// The WebSocket fallback is covered where sessions detect their transport (stats.test.ts):
// a dial that reads as one would mark the URL as WebSocket-preferred for later tests.
const silent: { name: string; shape: (quic: MockTransport) => void }[] = [
	{
		name: "WebTransport without getStats",
		shape: (quic) => {
			(quic as unknown as { getStats?: unknown }).getStats = undefined;
		},
	},
];

for (const kind of silent) {
	test(`a reservation over ${kind.name} starts no sampling`, async () => {
		const clock = manual();
		const stub = function StubWebTransport() {
			const pair = createMockTransportPair(Lite.ALPN_06, { stats: { estimatedSendRate: 2_000_000 } });
			kind.shape(pair.client);
			void accept(pair.server, url);
			return pair.client;
		};
		globalThis.WebTransport = stub as unknown as typeof WebTransport;
		const snapshots = spyOn(Lite.Connection.prototype, "stats");

		const connection = new Connection({ url });
		try {
			await clock.advance(Duration.ZERO);
			expect(connection.status.peek()).toBe("connected");
			const allocator = connection.allocator.peek();
			if (!allocator) throw new Error("missing allocator");

			const track = new TrackProducer("video", { priority: 60 });
			track.subscribe();
			const reservation = allocator.reserve(track.demand(), 4_000_000);
			await clock.advance(Duration.millis(350));
			expect(snapshots).toHaveBeenCalledTimes(0);
			// The estimate stays unknown, so the sender holds its rate.
			expect(reservation.peek()).toBeUndefined();
			reservation.close();
			track.close();
		} finally {
			connection.close();
			snapshots.mockRestore();
		}
	});
}

test("a private connection still exposes an allocator", async () => {
	stubTransport({ estimatedSendRate: 2_000_000 });

	const connection = new Connection({
		url,
		share: false,
		websocket: false,
	});
	try {
		await waitUntil(() => connection.status.peek() === "connected");
		const allocator = connection.allocator.peek();
		if (!allocator) throw new Error("missing allocator");

		const track = new TrackProducer("video", { priority: 60 });
		track.subscribe();
		const reserved = allocator.reserve(track.demand(), 4_000_000);

		await waitUntil(() => reserved.peek() === 2_000_000);
	} finally {
		connection.close();
	}
});
