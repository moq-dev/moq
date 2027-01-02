import { expect, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Effect } from "@moq/signals";
import { useManualClock } from "../clock.test-util.ts";
import * as Ietf from "../ietf/index.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair, type MockTransport } from "../mock.ts";
import { connect } from "./connect.test-util.ts";
import { type AcceptProps, accept as acceptSession } from "./index.ts";
import { Reload } from "./reload.ts";
import { canEstimate, estimates, inspect, sampling, statsOf, type TransportStats, transportStats } from "./stats.ts";

const manual = useManualClock();

function accept(transport: WebTransport, url: URL, props: Omit<AcceptProps, "transport" | "url"> = {}) {
	return acceptSession({ transport, url, ...props });
}

function fakeQuic(stats: TransportStats): WebTransport {
	return { getStats: () => Promise.resolve(stats) } as unknown as WebTransport;
}

test("transportStats maps the W3C dictionary and normalizes a null send rate", async () => {
	const stats = await transportStats(
		fakeQuic({
			smoothedRtt: 25,
			estimatedSendRate: null,
			bytesSent: 1,
			bytesReceived: 2,
			bytesLost: 3,
			packetsSent: 4,
			packetsReceived: 5,
			packetsLost: 6,
		}),
	);
	expect(stats.rtt).toEqual(Duration.millis(25));
	expect(stats.estimatedSendRate).toBeUndefined();
	expect(stats.bytesSent).toBe(1);
	expect(stats.bytesReceived).toBe(2);
	expect(stats.bytesLost).toBe(3);
	expect(stats.packetsSent).toBe(4);
	expect(stats.packetsReceived).toBe(5);
	expect(stats.packetsLost).toBe(6);

	// Browsers don't report an RTT today, so the field is usually absent.
	expect((await transportStats(fakeQuic({ bytesSent: 10 }))).rtt).toBeUndefined();
});

test("the baseline holds through a queue, then follows a lasting reroute", async () => {
	const clock = manual();
	const raw = { smoothedRtt: 30, minRtt: 3 };
	const quic = fakeQuic(raw);
	expect((await transportStats(quic)).minRtt).toEqual(Duration.millis(30));
	await clock.advance(Duration.secs(20));
	raw.smoothedRtt = 280;
	expect(await transportStats(quic)).toMatchObject({ rtt: Duration.millis(280), minRtt: Duration.millis(30) });
	raw.smoothedRtt = 90;
	await clock.advance(Duration.millis(39_999));
	expect((await transportStats(quic)).minRtt).toEqual(Duration.millis(30));
	await clock.advance(Duration.millis(1));
	expect((await transportStats(quic)).minRtt).toEqual(Duration.millis(90));
	await clock.advance(Duration.secs(120));
	raw.smoothedRtt = 120;
	expect((await transportStats(quic)).minRtt).toEqual(Duration.millis(120));
	expect((await transportStats(fakeQuic({ smoothedRtt: 0, estimatedSendRate: 1 }))).minRtt).toEqual(Duration.ZERO);
});

test("transportStats returns an empty snapshot without getStats or when it rejects", async () => {
	expect(await transportStats({} as WebTransport)).toEqual({});

	const rejecting = { getStats: () => Promise.reject(new Error("nope")) } as unknown as WebTransport;
	expect(await transportStats(rejecting)).toEqual({});
});

test("transportStats ignores non-finite and negative smoothedRtt without dropping other counters", async () => {
	for (const smoothedRtt of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY, -1]) {
		const raw = {
			smoothedRtt,
			estimatedSendRate: 2_000_000,
			creditStalls: 3,
			bytesSent: 512,
		};
		const stats = await transportStats(fakeQuic(raw));
		expect(stats.rtt).toBeUndefined();
		expect(stats.minRtt).toBeUndefined();
		expect(stats.estimatedSendRate).toBe(2_000_000);
		expect(stats.creditStalls).toBe(3);
		expect(stats.bytesSent).toBe(512);

		// Raw readers (such as PROBE senders) also see invalid smoothedRtt stripped.
		const observed = await statsOf(fakeQuic(raw))?.();
		expect(observed?.smoothedRtt).toBeUndefined();
		expect(observed?.estimatedSendRate).toBe(2_000_000);
		const inspected = await inspect(fakeQuic(raw));
		expect(inspected?.smoothedRtt).toBeUndefined();
		expect(inspected?.estimatedSendRate).toBe(2_000_000);
	}
});

test("stats() snapshots the transport on demand", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06, {
		stats: { estimatedSendRate: 2_000_000, bytesSent: 1_234, packetsLost: 3 },
	});
	const url = new URL("https://example.com/");
	const [client, server] = await Promise.all([connect(url, { transport: pair.client }), accept(pair.server, url)]);
	try {
		const first = await client.stats();
		expect(first.estimatedSendRate).toBe(2_000_000);
		expect(first.bytesSent).toBe(1_234);
		expect(first.packetsLost).toBe(3);
		expect(first.bytesReceived).toBeUndefined();

		// Each call queries the transport again, so a caller controls its own sampling.
		pair.client.stats.bytesSent = 5_678;
		expect((await client.stats()).bytesSent).toBe(5_678);
	} finally {
		client.abort();
		server.abort();
	}
});

test("stats() exposes WebSocket credit stalls without enabling rate estimates", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	Object.assign(pair.client, { transport: "websocket" });
	const url = new URL("https://example.com/");
	const [client, server] = await Promise.all([connect(url, { transport: pair.client }), accept(pair.server, url)]);
	try {
		pair.client.stats = { creditStalls: 2, creditStalled: Duration.millis(17) };
		expect(await client.stats()).toMatchObject(pair.client.stats);
		expect(estimates(client)).toBe(false);
		expect(sampling(client)).toBe(true);
	} finally {
		client.abort();
		server.abort();
	}
});

test("stats() has no transport counters on a transport without getStats", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	(pair.client as unknown as { getStats?: unknown }).getStats = undefined;
	const url = new URL("https://example.com/");
	const [client, server] = await Promise.all([connect(url, { transport: pair.client }), accept(pair.server, url)]);
	try {
		// Only the session's own counter, which needs nothing from the transport.
		expect(await client.stats()).toEqual({ datagramsUnrouted: 0 });
	} finally {
		client.abort();
		server.abort();
	}
});

test("probe starts empty and stays empty without PROBE support", async () => {
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18, { stats: { bytesReceived: 42 } });
	const url = new URL("https://example.com/");
	const [client, server] = await Promise.all([connect(url, { transport: pair.client }), accept(pair.server, url)]);
	try {
		// moq-transport has no PROBE, but the transport counters still work.
		expect(client.probe.peek()).toEqual({});
		expect((await client.stats()).bytesReceived).toBe(42);
	} finally {
		client.abort();
		server.abort();
	}
});

// Each wire transport, imitated on a mock so only what it can report differs.
const kinds: { name: string; estimates: boolean; shape: (quic: MockTransport) => void }[] = [
	{ name: "WebTransport with getStats", estimates: true, shape: () => {} },
	{
		name: "WebTransport without getStats",
		estimates: false,
		// Shipping Chromium and Safari implement no getStats().
		shape: (quic) => {
			(quic as unknown as { getStats?: unknown }).getStats = undefined;
		},
	},
	{
		name: "the WebSocket fallback",
		estimates: false,
		// A qmux session labels itself as the fallback; the mock keeps its own behavior.
		shape: (quic) => {
			Object.assign(quic, { transport: "websocket" });
		},
	},
];

for (const kind of kinds) {
	for (const alpn of [Lite.ALPN_06, Ietf.ALPN.DRAFT_18]) {
		test(`a ${alpn} session over ${kind.name} ${kind.estimates ? "can" : "cannot"} report a send-rate estimate`, async () => {
			const pair = createMockTransportPair(alpn, { stats: { estimatedSendRate: 2_000_000 } });
			kind.shape(pair.client);
			expect(canEstimate(pair.client)).toBe(kind.estimates);
			const url = new URL("https://example.com/");
			const [client, server] = await Promise.all([
				connect(url, { transport: pair.client }),
				accept(pair.server, url),
			]);
			try {
				expect(estimates(client)).toBe(kind.estimates);
				expect(estimates(server)).toBe(true);
			} finally {
				client.abort();
				server.abort();
			}
		});
	}
}

test("lite opens SETUP during inspection and shares its only sample", async () => {
	using clock = manual();
	const pair = createMockTransportPair(Lite.ALPN_06);
	const sample = Promise.withResolvers<Awaited<ReturnType<typeof pair.client.getStats>>>();
	const stats = spyOn(pair.client, "getStats").mockImplementation(() => sample.promise);
	const open = spyOn(pair.client, "createUnidirectionalStream");
	const url = new URL("https://example.com/");
	const pending = connect(url, { transport: pair.client });
	await clock.advance(Duration.ZERO);
	const opened = open.mock.calls.length;
	sample.resolve({ datagrams: {}, smoothedRtt: 12 });
	const client = await pending;
	try {
		await clock.advance(Duration.ZERO);
		expect(stats).toHaveBeenCalledTimes(1);
		expect(opened).toBeGreaterThan(0);
	} finally {
		client.abort();
	}
});

// Safari's stub getStats() reports a 0 RTT: decided once at setup, it reads as no getStats().
test("a session whose getStats reports a 0 RTT at setup is treated as having none", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06, { stats: { smoothedRtt: 0, bytesSent: 0 } });
	const url = new URL("https://example.com/");
	const [client, server] = await Promise.all([connect(url, { transport: pair.client }), accept(pair.server, url)]);
	try {
		expect(estimates(client)).toBe(false);
		const stats = await client.stats();
		expect(stats.rtt).toBeUndefined();
		expect(stats.minRtt).toBeUndefined();
		expect(stats.bytesSent).toBeUndefined();
		// A real RTT later doesn't revive it; only the setup-time answer counts.
		pair.client.stats = { smoothedRtt: 20 };
		expect(canEstimate(pair.client)).toBe(false);
	} finally {
		client.abort();
		server.abort();
	}
});

test("Reload exposes its established session stats and probe only while connected", async () => {
	const original = globalThis.WebTransport;
	const pair = createMockTransportPair(Lite.ALPN_06, { stats: { bytesSent: 99 } });
	// `new` on a function returning an object yields that object, handing connect() the mock.
	const stub = function StubWebTransport() {
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
	const url = new URL("https://example.com/");
	const reload = new Reload({ enabled: true, url, websocket: false });
	try {
		const server = await accept(pair.server, url);
		while (!reload.established.peek()) {
			await yieldNow();
		}
		expect((await reload.established.peek()?.stats())?.bytesSent).toBe(99);
		expect(reload.probe.peek()).toEqual({});

		server.abort();
		while (reload.established.peek()) {
			await yieldNow();
		}
		expect(reload.status.peek()).toBe("disconnected");
		expect(await reload.established.peek()?.stats()).toBeUndefined();
		await yieldNow();
		expect(reload.probe.peek()).toBeUndefined();
	} finally {
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("Reload samples WebSocket credit stalls for observers", async () => {
	const original = globalThis.WebTransport;
	const pair = createMockTransportPair(Lite.ALPN_06, {
		stats: { creditStalls: 2, creditStalled: Duration.millis(17) },
	});
	Object.assign(pair.client, { transport: "websocket" });
	globalThis.WebTransport = function StubWebTransport() {
		return pair.client;
	} as unknown as typeof WebTransport;
	const url = new URL("https://example.com/");
	const reload = new Reload({ enabled: true, url, websocket: false });
	const stop = reload.sample.subscribe(() => {});
	try {
		await accept(pair.server, url);
		while (reload.sample.peek()?.creditStalls === undefined) await yieldNow();
		expect(reload.sample.peek()).toMatchObject({
			creditStalls: 2,
			creditStalled: Duration.millis(17),
		});
	} finally {
		stop();
		reload.close();
		globalThis.WebTransport = original;
	}
});

test("a lite connection probes only while its estimate is observed", async () => {
	const clock = manual();
	const drain = () => clock.advance(Duration.ZERO);
	const pair = createMockTransportPair(Lite.ALPN_06, { stats: { estimatedSendRate: 1_000_000 } });
	const open = pair.client.createBidirectionalStream.bind(pair.client);
	let finished = 0;
	const opening = spyOn(pair.client, "createBidirectionalStream").mockImplementation(async (options) => {
		const stream = await open(options);
		const writer = stream.writable.getWriter();
		return {
			readable: stream.readable,
			writable: new WritableStream<Uint8Array>({
				write: (chunk) => writer.write(chunk),
				close: () => {
					finished++;
					return writer.close();
				},
				abort: (reason) => writer.abort(reason),
			}),
		};
	});
	const url = new URL("https://example.com/");
	const [client, server] = await Promise.all([connect(url, { transport: pair.client }), accept(pair.server, url)]);
	let stop = () => {};
	let effect: Effect | undefined;
	try {
		await drain();
		expect(client.probe.peek()).toEqual({});
		expect(pair.client.sendStreams.bidi).toHaveLength(0);
		stop = client.probe.subscribe(() => {});
		await drain();
		expect(pair.client.sendStreams.bidi).toHaveLength(1);
		const values: unknown[] = [];
		effect = new Effect((effect) => {
			values.push(effect.get(client.probe));
		});
		await drain();
		await clock.advance(Duration.millis(100));
		expect(values.at(-1)).toMatchObject({ estimatedRecvRate: 1_000_000 });
		// A reactive one-shot listener reattaches without dropping demand between updates.
		expect(pair.client.sendStreams.bidi).toHaveLength(1);
		stop();
		await drain();
		expect(finished).toBe(0);
		effect.close();
		await drain();
		expect(finished).toBe(1);
		expect(client.probe.peek()).toEqual({});
		stop = client.probe.subscribe(() => {});
		await drain();
		expect(pair.client.sendStreams.bidi).toHaveLength(2);
	} finally {
		stop();
		effect?.close();
		await drain();
		client.abort();
		server.abort();
		opening.mockRestore();
	}
});
