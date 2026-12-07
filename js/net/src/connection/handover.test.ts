import { afterEach, expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { ALPN } from "../ietf/version.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Timestamp } from "../time.ts";
import { wireOf } from "../wire.ts";
import { accept } from "./accept.ts";
import { busy } from "./busy.test-util.ts";
import { connect } from "./connect.ts";
import { Connection, resetShared } from "./pool.ts";
import { Reload } from "./reload.ts";

const original = globalThis.WebTransport;

afterEach(() => {
	resetShared();
	globalThis.WebTransport = original;
});

/** One accepted session: its server side, and whether it closed. */
interface Dial {
	server: WebTransport;
	closed: boolean;
}

/**
 * Stand in for a relay behind any URL: every dial gets a fresh lite-07 session serving
 * `origin`, so each one publishes the same broadcasts with the same identity.
 */
function relay(origin = new OriginProducer()): { dials: Dial[]; origin: OriginProducer } {
	const dials: Dial[] = [];
	const stub = function StubWebTransport(url: string | URL) {
		const pair = createMockTransportPair(Lite.ALPN_07);
		const dial: Dial = { server: pair.server, closed: false };
		dials.push(dial);
		const closed = () => {
			dial.closed = true;
		};
		void pair.server.closed.then(closed, closed);
		void accept({ transport: pair.server, url: new URL(url), publish: origin.consume() });
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
	return { dials, origin };
}

// Run the mock sessions, letting time pass only once they settle, until `pred` holds.
async function elapse(clock: Manual, pred: () => boolean): Promise<void> {
	for (;;) {
		for (let i = 0; i < 10 && !pred(); i++) await yieldNow();
		if (pred()) return;
		await clock.fire();
	}
}

const url = new URL("https://relay.example/room");
const handover = Duration.millis(200);

test("handover() moves a reader to the successor session without losing a frame", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const { dials, origin } = relay();
	const route = origin.route(Path.from("cam"));
	const track = route.broadcast.createTrack("video");
	if (!track) throw new Error("a fresh broadcast already had the track");
	let sent = 0;
	const write = () => {
		track.writeFrame({ payload: new Uint8Array([sent & 0xff]), timestamp: Timestamp.unscaled(sent) });
		sent++;
	};

	const consume = new OriginProducer();
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		versions: [Lite.ALPN_07],
		consume,
		// Long, so the predecessor closing shows its readers moved rather than its window ending.
		goaway: { handover: Duration.secs(60) },
	});
	const watched = consume.follow(Path.from("cam"));
	const received: number[] = [];
	let failed: unknown;
	try {
		await elapse(clock, () => watched.active.peek() !== undefined);
		const reader = watched.active.peek()?.track("video").subscribe().ordered();
		if (!reader) throw new Error("no broadcast");
		void (async () => {
			for (let frame = await reader.readFrame(); frame; frame = await reader.readFrame()) {
				received.push(Number(frame.group));
			}
		})().catch((err: unknown) => {
			failed = err;
		});
		write();
		await elapse(clock, () => received.length === 1);
		// Past the healthy bar, so the successor dials at once.
		await clock.advance(Duration.secs(2));
		const first = reload.established.peek();

		reload.handover();
		// Frames keep coming while the successor dials and the predecessor drains.
		for (let i = 0; i < 5; i++) {
			write();
			await elapse(clock, () => received.length === sent);
		}
		await elapse(clock, () => dials.length === 2 && reload.established.peek() !== first);
		expect(reload.status.peek()).toBe("connected");
		for (let i = 0; i < 5; i++) {
			write();
			await elapse(clock, () => received.length === sent);
		}
		// The reader moved to the successor's route, so the predecessor carries nothing and closes
		// long before its window ends.
		const served = clock.now();
		await elapse(clock, () => dials[0]?.closed === true);
		expect(clock.now().since(served).lt(Duration.secs(60))).toBe(true);
		for (let i = 0; i < 5; i++) {
			write();
			await elapse(clock, () => received.length === sent);
		}
		expect(failed).toBeUndefined();
		expect(received).toEqual(Array.from({ length: sent }, (_, i) => i));
		expect(dials.length).toBe(2);
		expect(dials[1]?.closed).toBe(false);
	} finally {
		watched.close();
		reload.close();
		consume.close();
		route.broadcast.close();
		installed.close();
	}
});

test("handover() during a dial hands over once that session serves, and calls coalesce", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const { dials } = relay();
	const reload = new Reload({ url, websocket: { enabled: false }, versions: [Lite.ALPN_07], goaway: { handover } });
	try {
		// Asked twice while the first dial is under way: one handover follows it.
		await elapse(clock, () => dials.length === 1);
		expect(reload.established.peek()).toBeUndefined();
		reload.handover();
		reload.handover();
		await elapse(clock, () => reload.established.peek() !== undefined);
		const first = reload.established.peek();
		await elapse(clock, () => dials.length === 2 && reload.established.peek() !== first);
		await clock.advance(Duration.secs(5));
		await elapse(clock, () => dials[0]?.closed === true);
		expect(dials.length).toBe(2);
	} finally {
		reload.close();
		installed.close();
	}
});

test("handover() while a predecessor still drains waits until it is gone", async () => {
	const clock = new Manual();
	const installed = clock.install();
	// Only the first session serves what keeps it busy, so its reader has nowhere to move.
	const served = new OriginProducer();
	const dials: Dial[] = [];
	const stub = function StubWebTransport(to: string | URL) {
		const pair = createMockTransportPair(Lite.ALPN_07);
		const dial: Dial = { server: pair.server, closed: false };
		const closed = () => {
			dial.closed = true;
		};
		void pair.server.closed.then(closed, closed);
		const publish = dials.length === 0 ? served : new OriginProducer();
		dials.push(dial);
		void accept({ transport: pair.server, url: new URL(to), publish: publish.consume() });
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		versions: [Lite.ALPN_07],
		goaway: { handover: Duration.secs(5) },
	});
	try {
		await elapse(clock, () => reload.established.peek() !== undefined);
		busy(reload.established.peek(), served);
		await clock.advance(Duration.secs(2));
		const first = reload.established.peek();
		reload.handover();
		await elapse(clock, () => dials.length === 2 && reload.established.peek() !== first);
		const second = reload.established.peek();

		// Held while the busy predecessor drains: no third dial until its window ends.
		await clock.advance(Duration.secs(2));
		reload.handover();
		await clock.advance(Duration.secs(1));
		expect(dials.length).toBe(2);
		expect(dials[0]?.closed).toBe(false);
		await elapse(clock, () => dials[0]?.closed === true);
		await elapse(clock, () => dials.length === 3 && reload.established.peek() !== second);
		expect(reload.status.peek()).toBe("connected");
	} finally {
		reload.close();
		installed.close();
	}
});

test("a predecessor serving again after its synced successor closed is not retired once idle", async () => {
	const clock = new Manual();
	const installed = clock.install();
	// Only the first session serves what keeps it busy, so its reader stays until released.
	const served = new OriginProducer();
	const dials: Dial[] = [];
	const stub = function StubWebTransport(to: string | URL) {
		const pair = createMockTransportPair(Lite.ALPN_07);
		const dial: Dial = { server: pair.server, closed: false };
		const closed = () => {
			dial.closed = true;
		};
		void pair.server.closed.then(closed, closed);
		const publish = dials.length === 0 ? served : new OriginProducer();
		dials.push(dial);
		void accept({ transport: pair.server, url: new URL(to), publish: publish.consume() });
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		versions: [Lite.ALPN_07],
		goaway: { handover: Duration.secs(5) },
	});
	const route = served.route(Path.from("busy"));
	route.broadcast.createTrack("busy");
	try {
		await elapse(clock, () => reload.established.peek() !== undefined);
		const first = reload.established.peek();
		if (!first) throw new Error("no session");
		const reader = wireOf(first).consume(Path.from("busy")).track("busy").subscribe().ordered();
		void reader.readFrame().catch(() => {});
		await elapse(clock, () => !first.idle.peek());
		await clock.advance(Duration.secs(2));
		reload.handover();
		await elapse(clock, () => dials.length === 2 && reload.established.peek() !== first);
		const second = reload.established.peek();
		await elapse(clock, () => second?.synced.peek() === true);

		// The successor drops, so the predecessor serves again. Once idle it has no successor to
		// hand its readers to, so it keeps serving rather than leaving nothing.
		dials[1]?.server.close();
		await elapse(clock, () => reload.established.peek() === first);
		reader.close();
		for (let i = 0; i < 20 && !first.idle.peek(); i++) await yieldNow();
		expect(first.idle.peek()).toBe(true);
		for (let i = 0; i < 20; i++) await yieldNow();
		expect(dials[0]?.closed).toBe(false);
		expect(reload.established.peek()).toBe(first);
	} finally {
		reload.close();
		route.broadcast.close();
		installed.close();
	}
});

test("handover() with no session and no dial does nothing", async () => {
	const { dials } = relay();
	const reload = new Reload({ url, websocket: { enabled: false }, enabled: false, versions: [Lite.ALPN_07] });
	try {
		reload.handover();
		reload.enabled.set(true);
		const clock = new Manual();
		const installed = clock.install();
		try {
			await elapse(clock, () => reload.established.peek() !== undefined);
			await clock.advance(Duration.secs(5));
			expect(dials.length).toBe(1);
		} finally {
			installed.close();
		}
	} finally {
		reload.close();
	}
});

test("a handover asked again right away waits out the backoff", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const { dials } = relay();
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		versions: [Lite.ALPN_07],
		goaway: { handover },
		backoff: { initial: Duration.secs(1), healthy: Duration.secs(10) },
	});
	try {
		await elapse(clock, () => reload.established.peek() !== undefined);
		reload.handover();
		// Younger than the healthy bar, so the successor's dial waits out the backoff.
		await yieldNow();
		await yieldNow();
		expect(dials.length).toBe(1);
		await elapse(clock, () => dials.length === 2);
		expect(reload.status.peek()).toBe("connected");
	} finally {
		reload.close();
		installed.close();
	}
});

test("a shared connection refuses to hand over", () => {
	relay();
	const shared = new Connection({ url });
	try {
		expect(() => shared.handover()).toThrow("a shared connection cannot hand over");
	} finally {
		shared.close();
	}
	const own = new Connection({ url, websocket: { enabled: false } });
	try {
		own.handover();
	} finally {
		own.close();
	}
});

for (const [kind, protocol] of [
	["lite", Lite.ALPN_07],
	["ietf", ALPN.DRAFT_22],
] as const) {
	test(`leaving a ${kind} session ranks its routes as draining, as a peer's GOAWAY does`, async () => {
		const pair = createMockTransportPair(protocol);
		const publish = new OriginProducer();
		const route = publish.route(Path.from("cam"));
		const [client, server] = await Promise.all([
			connect({ url, transport: pair.client, consume: new OriginProducer() }),
			accept({ transport: pair.server, url, publish: publish.consume() }),
		]);
		const announced = client.routes();
		try {
			const start = await announced.next();
			expect(start?.kind).toBe("start");
			expect(start?.route.draining ?? false).toBe(false);
			expect(client.idle.peek()).toBe(true);

			wireOf(client).leave();
			const update = await announced.next();
			expect(update?.kind).toBe("update");
			expect(update?.route.draining).toBe(true);
			// Leaving is ours alone: the session reads no GOAWAY from the peer.
			expect(client.draining.peek()).toBeUndefined();
		} finally {
			announced.close();
			client.abort();
			server.abort();
			route.broadcast.close();
		}
	});
}
