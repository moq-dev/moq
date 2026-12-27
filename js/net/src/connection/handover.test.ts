import { afterEach, expect, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import type { Grant, Request } from "../auth.ts";
import { useManualClock } from "../clock.test-util.ts";
// Loaded up front: a moq-transport session imports it on first use, which a Manual clock cannot wait out.
import "../ietf/connection.ts";
import { captureGoaway } from "../ietf/goaway.test-util.ts";
import { ALPN } from "../ietf/version.ts";
import { AnnounceStream } from "../lite/announce_stream.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Stream } from "../stream.ts";
import { Timestamp } from "../time.ts";
import { wireOf } from "../wire.ts";
import { accept } from "./accept.ts";
import { busy } from "./busy.test-util.ts";
import { connect } from "./connect.ts";
import { resetShared } from "./pool.ts";
import { Reload } from "./reload.ts";
import type { Session } from "./session.ts";

const original = globalThis.WebTransport;

afterEach(() => {
	resetShared();
	globalThis.WebTransport = original;
});

/** One accepted session: its server side, and whether it closed. */
interface Dial {
	server: WebTransport;
	closed: boolean;
	/** Send a GOAWAY, naming a deadline where the wire carries one. */
	goaway: (timeout?: Duration) => Promise<void>;
}

const manual = useManualClock();

/** What a stub {@link relay} does with its sessions. */
interface RelayProps {
	/** What each session serves, by default one origin for all. */
	serving?: (dial: number) => OriginProducer;
	/** What every session's announcements go to. */
	consume?: OriginProducer;
	/** Called with each session once accepted. */
	accepted?: (session: Session, dial: number) => void;
	protocol?: string;
}

/**
 * Stand in for a relay behind any URL: every dial gets a fresh session, by default lite-07, so each
 * publishes the same broadcasts with the same identity.
 */
function relay({ serving, consume, accepted, protocol = Lite.ALPN_07 }: RelayProps = {}): {
	dials: Dial[];
	origin: OriginProducer;
} {
	const dials: Dial[] = [];
	const origin = new OriginProducer();
	const stub: unknown = function StubWebTransport(url: string | URL) {
		const pair = createMockTransportPair(protocol);
		const index = dials.length;
		const publish = serving?.(index) ?? origin;
		const goaway = protocol === ALPN.DRAFT_22 ? captureGoaway(pair.server) : () => liteGoaway(pair.server);
		const dial: Dial = { server: pair.server, closed: false, goaway };
		dials.push(dial);
		const closed = () => {
			dial.closed = true;
		};
		void pair.server.closed.then(closed, closed);
		// A test that ends a session mid-handshake fails its accept, which is not under test.
		void accept({ transport: pair.server, url: new URL(url), publish: publish.consume(), consume }).then(
			(session) => accepted?.(session, index),
			() => {},
		);
		return pair.client;
	};
	globalThis.WebTransport = stub as typeof WebTransport;
	return { dials, origin };
}

async function liteGoaway(server: WebTransport): Promise<void> {
	const stream = await Stream.open(server, { version: Lite.Version.DRAFT_07 });
	await stream.writer.u53(Lite.StreamId.Goaway);
	await new Lite.Goaway("").encode(stream.writer, Lite.Version.DRAFT_07);
}

/** Lets the installed transport's dials be refused for a while. */
function refusable(): { refusing: boolean } {
	const gate = { refusing: false };
	const serve = globalThis.WebTransport;
	const stub: unknown = function RefusingWebTransport(to: string | URL) {
		if (!gate.refusing) return new serve(to);
		const refused = Promise.reject(new Error("refused"));
		refused.catch(() => {});
		return { ready: refused, closed: refused, close() {} };
	};
	globalThis.WebTransport = stub as typeof WebTransport;
	return gate;
}

// Run the mock sessions, letting time pass only once they settle, until `pred` holds.
async function elapse(clock: Manual, pred: () => boolean): Promise<void> {
	for (;;) {
		for (let i = 0; i < 10 && !pred(); i++) await yieldNow();
		if (pred()) return;
		await clock.fire();
	}
}

/** Collect the kind of every route event `origin` shows, subscribing to nothing. */
function watch(origin: OriginProducer): { kinds: string[]; stop: () => void } {
	const announced = origin.consume().routes();
	const kinds: string[] = [];
	void (async () => {
		for (let event = await announced.next(); event; event = await announced.next()) kinds.push(event.kind);
	})();
	return { kinds, stop: () => announced.close() };
}

/** The path a token names, which is all it grants. */
const scope = (request: Request): string => new TextDecoder().decode(request.token);

const subscribing = (...paths: string[]): Grant => ({
	publish: new Path.Prefixes(),
	subscribe: new Path.Prefixes(paths.map((path) => Path.Prefix.parse(path))),
});

const url = new URL("https://relay.example/room");
const handover = Duration.millis(200);

test("handover() moves a reader to the successor session without losing a frame", async () => {
	const clock = manual();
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
	}
});

test("handover() during a dial hands over once that session serves, and calls coalesce", async () => {
	const clock = manual();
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
	}
});

test("handover() during a dial that then fails is met by the next dial", async () => {
	const clock = manual();
	const { dials } = relay();
	const inner = globalThis.WebTransport;
	const stub: unknown = function StubWebTransport(url: string | URL) {
		const client = new inner(url);
		if (dials.length === 2) {
			reload.handover();
			client.close();
		}
		return client;
	};
	globalThis.WebTransport = stub as typeof WebTransport;
	const reload = new Reload({ url, websocket: { enabled: false }, versions: [Lite.ALPN_07], goaway: { handover } });
	try {
		await elapse(clock, () => reload.established.peek() !== undefined);
		dials[0]?.server.close();
		// The dial after the failed one took the latest tokens, so its session does not hand over.
		await elapse(clock, () => dials.length === 3 && reload.established.peek() !== undefined);
		for (let i = 0; i < 20; i++) await clock.advance(Duration.millis(500));
		expect(dials.length).toBe(3);
	} finally {
		reload.close();
	}
});

test("handover() while a predecessor still drains waits until it is gone", async () => {
	const clock = manual();
	// Only the first session serves what keeps it busy, so its reader has nowhere to move.
	const served = new OriginProducer();
	const { dials } = relay({ serving: (dial) => (dial === 0 ? served : new OriginProducer()) });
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
	}
});

test("a predecessor serving again after its synced successor closed is not retired once idle", async () => {
	const clock = manual();
	// Only the first session serves what keeps it busy, so its reader stays until released.
	const served = new OriginProducer();
	const { dials } = relay({ serving: (dial) => (dial === 0 ? served : new OriginProducer()) });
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
		await elapse(clock, () => !wireOf(first).work.zero.peek());
		await clock.advance(Duration.secs(2));
		reload.handover();
		await elapse(clock, () => dials.length === 2 && reload.established.peek() !== first);
		const second = reload.established.peek();
		await elapse(clock, () => second !== undefined && wireOf(second).announcing.zero.peek());

		// The successor drops, so the predecessor serves again. Once idle it has no successor to
		// hand its readers to, so it keeps serving rather than leaving nothing.
		dials[1]?.server.close();
		await elapse(clock, () => reload.established.peek() === first);
		reader.close();
		for (let i = 0; i < 20 && !wireOf(first).work.zero.peek(); i++) await yieldNow();
		expect(wireOf(first).work.zero.peek()).toBe(true);
		for (let i = 0; i < 20; i++) await yieldNow();
		expect(dials[0]?.closed).toBe(false);
		expect(reload.established.peek()).toBe(first);
	} finally {
		reload.close();
		route.broadcast.close();
	}
});

test("a successor that closes stops the window of the session we left", async () => {
	const clock = manual();
	const served = new OriginProducer();
	const { dials } = relay({ serving: (dial) => (dial === 0 ? served : new OriginProducer()) });
	const gate = refusable();
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		versions: [Lite.ALPN_07],
		goaway: { handover: Duration.secs(5) },
	});
	try {
		await elapse(clock, () => reload.established.peek() !== undefined);
		const first = reload.established.peek();
		busy(first, served);
		await clock.advance(Duration.secs(2));
		reload.handover();
		await elapse(clock, () => dials.length === 2 && reload.established.peek() !== first);

		// The only session serving outlives the window its closed successor started.
		gate.refusing = true;
		dials[1]?.server.close();
		await elapse(clock, () => reload.established.peek() === first);
		for (let i = 0; i < 20; i++) await clock.advance(Duration.secs(1));
		expect(reload.established.peek()).toBe(first);
		expect(dials[0]?.closed).toBe(false);

		// The next successor starts it again.
		gate.refusing = false;
		await elapse(clock, () => dials.length === 3 && reload.established.peek() !== first);
		const replaced = clock.now();
		await elapse(clock, () => dials[0]?.closed === true);
		expect(clock.now().since(replaced)).toEqual(Duration.secs(5));
	} finally {
		reload.close();
		warn.mockRestore();
	}
});

// moq-lite's GOAWAY carries no deadline, though its sender may still enforce one by closing.
for (const [version, protocol, timeout] of [
	["moq-transport-22", ALPN.DRAFT_22, Duration.secs(60)],
	[Lite.ALPN_07, Lite.ALPN_07, undefined],
] as const) {
	test(`a session drained over ${version} serves until replaced`, async () => {
		const clock = manual();
		const served = new OriginProducer();
		const { dials } = relay({ protocol, serving: (dial) => (dial === 0 ? served : new OriginProducer()) });
		const gate = refusable();
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const window = Duration.secs(5);
		const reload = new Reload({
			url,
			websocket: { enabled: false },
			versions: [version],
			goaway: { handover: window },
		});
		try {
			await elapse(clock, () => reload.established.peek() !== undefined);
			const first = reload.established.peek();
			busy(first, served);
			await clock.advance(Duration.secs(2));

			// Nothing replaces it for far longer than the window.
			gate.refusing = true;
			await dials[0]?.goaway(timeout);
			for (let i = 0; i < 20; i++) await clock.advance(Duration.secs(1));
			expect(reload.established.peek()).toBe(first);
			expect(dials[0]?.closed).toBe(false);

			// A replacement starts the window, and closing within it stops it.
			gate.refusing = false;
			await elapse(clock, () => dials.length === 2 && reload.established.peek() !== first);
			await clock.advance(Duration.secs(2));
			gate.refusing = true;
			dials[1]?.server.close();
			await elapse(clock, () => reload.established.peek() === first);
			for (let i = 0; i < 10; i++) await clock.advance(Duration.secs(1));
			expect(reload.established.peek()).toBe(first);
			expect(dials[0]?.closed).toBe(false);

			// The next replacement starts it again.
			gate.refusing = false;
			await elapse(clock, () => dials.length === 3 && reload.established.peek() !== first);
			const replaced = clock.now();
			await elapse(clock, () => dials[0]?.closed === true);
			expect(clock.now().since(replaced)).toEqual(window);
		} finally {
			reload.close();
			warn.mockRestore();
		}
	});
}

test("a drained session nothing replaces ends once the redials give up", async () => {
	const clock = manual();
	const served = new OriginProducer();
	const { dials } = relay({ serving: () => served });
	const gate = refusable();
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const timeout = Duration.secs(20);
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		backoff: { timeout },
		goaway: { handover: Duration.secs(1) },
	});
	try {
		await elapse(clock, () => reload.established.peek() !== undefined);
		busy(reload.established.peek(), served);
		await clock.advance(Duration.secs(2));

		gate.refusing = true;
		const drained = clock.now();
		await dials[0]?.goaway();
		await elapse(clock, () => dials[0]?.closed === true);
		expect(clock.now().since(drained).ge(timeout)).toBe(true);
		expect(reload.error.peek()).toBeDefined();
		expect(reload.established.peek()).toBeUndefined();
	} finally {
		reload.close();
		warn.mockRestore();
	}
});

test("the peer's deadline ends a drained session within its replacement's window", async () => {
	const clock = manual();
	const served = new OriginProducer();
	const { dials } = relay({
		protocol: ALPN.DRAFT_22,
		serving: (dial) => (dial === 0 ? served : new OriginProducer()),
	});
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		versions: ["moq-transport-22"],
		goaway: { handover: Duration.secs(5) },
	});
	try {
		await elapse(clock, () => reload.established.peek() !== undefined);
		const first = reload.established.peek();
		busy(first, served);
		await clock.advance(Duration.secs(2));
		const sent = clock.now();
		await dials[0]?.goaway(Duration.secs(3));
		await elapse(clock, () => dials.length === 2 && reload.established.peek() !== first);
		await elapse(clock, () => dials[0]?.closed === true);
		expect(clock.now().since(sent)).toEqual(Duration.secs(3));
		expect(dials[1]?.closed).toBe(false);
	} finally {
		reload.close();
	}
});

test("a broadcast on both sessions that nobody reads shows no end across a handover", async () => {
	const clock = manual();
	const { dials, origin } = relay();
	const route = origin.route(Path.from("cam"));
	const consume = new OriginProducer();
	const reload = new Reload({ url, websocket: { enabled: false }, versions: [Lite.ALPN_07], consume });
	const { kinds, stop } = watch(consume);
	try {
		await elapse(clock, () => kinds.length > 0);
		await clock.advance(Duration.secs(2));
		reload.handover();
		await elapse(clock, () => dials[0]?.closed === true);
		await clock.advance(Duration.secs(1));
		expect(dials.length).toBe(2);
		expect(kinds[0]).toBe("start");
		expect(kinds).not.toContain("end");
		expect(kinds).not.toContain("offline");
	} finally {
		stop();
		reload.close();
		consume.close();
		route.broadcast.close();
	}
});

// moq-lite-04 marks no end to the initial set, so nothing says the successor's routes are in.
test("an idle predecessor lasts its window where the version marks no initial set", async () => {
	const clock = manual();
	const { dials, origin } = relay({ protocol: Lite.ALPN_04 });
	const route = origin.route(Path.from("cam"));
	const consume = new OriginProducer();
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		versions: [Lite.ALPN_04],
		consume,
		goaway: { handover: Duration.secs(5) },
	});
	const announced = consume.consume().routes();
	let started = false;
	void announced.next().then(() => {
		started = true;
	});
	try {
		await elapse(clock, () => started);
		await clock.advance(Duration.secs(2));
		const first = reload.established.peek();
		reload.handover();
		await elapse(clock, () => dials.length === 2 && reload.established.peek() !== first);
		await clock.advance(Duration.secs(2));
		expect(dials[0]?.closed).toBe(false);
		await elapse(clock, () => dials[0]?.closed === true);
		expect(dials[1]?.closed).toBe(false);
	} finally {
		announced.close();
		reload.close();
		consume.close();
		route.broadcast.close();
	}
});

// Nothing says yet when the successor has announced what the predecessor did
// (quest/0.24/handover-outbound-announce-sync.md), so the predecessor lasts its window.
for (const [version, protocol] of [
	[Lite.ALPN_07, Lite.ALPN_07],
	[Lite.ALPN_05, Lite.ALPN_05],
	["moq-transport-22", ALPN.DRAFT_22],
] as const) {
	test(`a broadcast only published over ${version} shows no end across a handover`, async () => {
		const clock = manual();
		const seen = new OriginProducer();
		const { dials } = relay({ protocol, consume: seen });
		const publish = new OriginProducer();
		const route = publish.route(Path.from("cam"));
		const watching = watch(seen);
		const reload = new Reload({
			url,
			websocket: { enabled: false },
			versions: [version],
			publish: publish.consume(),
			goaway: { handover: Duration.secs(5) },
		});
		try {
			// Letting no time pass, since the moq-transport handshake outlasts the turns `elapse` gives it.
			while (watching.kinds.length === 0) await yieldNow();
			await clock.advance(Duration.secs(2));
			const first = reload.established.peek();
			reload.handover();
			while (dials.length < 2 || reload.established.peek() === first) await yieldNow();
			const served = clock.now();
			await elapse(clock, () => dials[0]?.closed === true);
			expect(clock.now().since(served)).toEqual(Duration.secs(5));
			await clock.advance(Duration.secs(1));
			expect(dials[1]?.closed).toBe(false);
			expect(watching.kinds[0]).toBe("start");
			expect(watching.kinds).not.toContain("end");
			expect(watching.kinds).not.toContain("offline");
		} finally {
			watching.stop();
			reload.close();
			route.broadcast.close();
			publish.close();
			seen.close();
		}
	});
}

test("a predecessor stays until its successor's every token is answered", async () => {
	const clock = manual();
	const held: Request[] = [];
	const { dials, origin } = relay({
		accepted: (session, dial) => {
			void (async () => {
				const requests = session.auth.requests();
				for (let request = await requests.next(); request; request = await requests.next()) {
					// The successor's acceptor takes its time over the second token.
					if (dial === 1 && scope(request) === "room/b") held.push(request);
					else request.accept(scope(request) === "" ? subscribing() : subscribing(scope(request)));
				}
			})();
		},
	});
	const routes = ["room/a/cam", "room/b/cam"].map((path) => origin.route(Path.from(path)));
	const consume = new OriginProducer();
	const watching = watch(consume);
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		versions: [Lite.ALPN_07],
		tokens: ["room/a", "room/b"],
		consume,
		goaway: { handover: Duration.secs(60) },
	});
	try {
		await elapse(clock, () => watching.kinds.length === 2);
		await clock.advance(Duration.secs(2));
		const first = reload.established.peek();
		reload.handover();
		await elapse(clock, () => held.length === 1 && reload.established.peek() !== first);
		await clock.advance(Duration.secs(5));
		expect(dials[0]?.closed).toBe(false);

		const answered = clock.now();
		for (const request of held) request.accept(subscribing("room/b"));
		await elapse(clock, () => dials[0]?.closed === true);
		expect(clock.now().since(answered).lt(Duration.secs(1))).toBe(true);
		await clock.advance(Duration.secs(1));
		expect(dials.length).toBe(2);
		expect(watching.kinds.filter((kind) => kind === "start").length).toBe(2);
		expect(watching.kinds).not.toContain("end");
		expect(watching.kinds).not.toContain("offline");
	} finally {
		watching.stop();
		reload.close();
		consume.close();
		for (const route of routes) route.broadcast.close();
	}
});

test("a session whose grant widens owes what it now shows", async () => {
	manual();
	const pair = createMockTransportPair(Lite.ALPN_07);
	const publish = new OriginProducer();
	const consume = new OriginProducer();
	const watching = watch(consume);
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client, consume }),
		accept({ transport: pair.server, url, publish: publish.consume() }),
	]);
	const wire = wireOf(client);
	const owed: boolean[] = [];
	try {
		const requests = server.auth.requests();
		const request = await requests.next();
		if (!request) throw new Error("no credential");
		const issued = request.accept(subscribing("room/a"));
		while (!wire.announcing.zero.peek()) await yieldNow();

		wire.announcing.zero.subscribe((zero) => owed.push(!zero));
		issued.update(subscribing("room/a", "room/b"));
		while (owed.length < 2) await yieldNow();
		expect(owed).toEqual([true, false]);
	} finally {
		watching.stop();
		client.abort();
		server.abort();
		consume.close();
		publish.close();
	}
});

test("handover() with no session and no dial does nothing", async () => {
	const clock = manual();
	const { dials } = relay();
	const reload = new Reload({ url, websocket: { enabled: false }, enabled: false, versions: [Lite.ALPN_07] });
	try {
		reload.handover();
		reload.enabled.set(true);
		await elapse(clock, () => reload.established.peek() !== undefined);
		await clock.advance(Duration.secs(5));
		expect(dials.length).toBe(1);
	} finally {
		reload.close();
	}
});

test("a handover asked again right away waits out the backoff", async () => {
	const clock = manual();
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
	}
});

// A relay closing a session ends its announcements first, perhaps before its initial set is in.
test("a session whose peer finishes announcing never reads as synced again", async () => {
	manual();
	const pair = createMockTransportPair(Lite.ALPN_07);
	const publish = new OriginProducer();
	const route = publish.route(Path.from("cam"));
	const consume = new OriginProducer();
	const announced = consume.consume().routes();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client, consume }),
		accept({ transport: pair.server, url, publish: publish.consume() }),
	]);
	const wire = wireOf(client);
	try {
		await announced.next();
		while (!wire.announcing.zero.peek()) await yieldNow();

		const left = new Promise<void>((resolve) => wire.onPeerLeaving(() => resolve()));
		await AnnounceStream.of(pair.server, Lite.Version.DRAFT_07).finish();
		await left;
		for (let i = 0; i < 10; i++) await yieldNow();
		expect(client.closed.peek()).toBeUndefined();
		expect(wire.announcing.zero.peek()).toBe(false);
	} finally {
		announced.close();
		client.abort();
		server.abort();
		consume.close();
		route.broadcast.close();
	}
});

for (const [kind, protocol] of [
	["lite", Lite.ALPN_07],
	["ietf", ALPN.DRAFT_22],
] as const) {
	test(`leaving a ${kind} session ranks its routes as draining, as a peer's GOAWAY does`, async () => {
		manual();
		const pair = createMockTransportPair(protocol);
		const publish = new OriginProducer();
		const route = publish.route(Path.from("cam"));
		const [client, server] = await Promise.all([
			connect({ url, transport: pair.client, consume: new OriginProducer() }),
			accept({ transport: pair.server, url, publish: publish.consume() }),
		]);
		const announced = client.wireRoutes();
		try {
			const start = await announced.next();
			expect(start?.kind).toBe("start");
			expect(start?.route.draining ?? false).toBe(false);
			expect(wireOf(client).work.zero.peek()).toBe(true);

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
