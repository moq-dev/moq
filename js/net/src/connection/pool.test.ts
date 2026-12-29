import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import { defined } from "../defined.test-util.ts";
import { SessionCode, SessionError } from "../error.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair, type MockTransport } from "../mock.ts";
import { Producer as OriginProducer, type Table } from "../origin.ts";
import * as Path from "../path.ts";
import { Stream, Writer } from "../stream.ts";
import * as Time from "../time.ts";
import { connect } from "./connect.ts";
import { type AcceptProps, accept as acceptSession } from "./index.ts";
import { Connection, resetShared } from "./pool.ts";
import { Reload } from "./reload.ts";

function publish(origin: Pick<Table, "route">, path: Path.Valid) {
	return origin.route(path).broadcast;
}

const url = new URL("https://example.com/pool");

function accept(transport: WebTransport, url: URL, props: Omit<AcceptProps, "transport" | "url"> = {}) {
	return acceptSession({ transport, url, ...props });
}

let clock: Manual;
let installed: Installed;

function advance(ms = 0): Promise<void> {
	return clock.advance(Duration.millis(ms));
}

const linger = 2000;

const original = globalThis.WebTransport;
const originalWebSocket = globalThis.WebSocket;

beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});

afterEach(async () => {
	resetShared();
	// Evicted entries are outside the pool and retire on their last lease's linger timer.
	await advance(linger);
	globalThis.WebTransport = original;
	globalThis.WebSocket = originalWebSocket;
	installed.close();
});

/** Hand out a live mock transport per dial, counting how many were opened. */
function stubTransports(): { count: () => number } {
	let count = 0;
	const stub = function StubWebTransport() {
		count++;
		const pair = createMockTransportPair(Lite.ALPN_05);
		void accept(pair.server, url);
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
	return { count: () => count };
}

test("a reconnecting connection rejects caller URL jwt with tokens or dials", () => {
	const target = new URL("https://example.com/pool?jwt=");
	expect(() => new Connection({ url: target, tokens: ["configured"] })).toThrow(TypeError);
	expect(() => new Connection({ url: target, tokens: new Connection.Dials() })).toThrow(TypeError);
});

test("two handles on one URL share a connection and an origin", async () => {
	const dials = stubTransports();

	const first = new Connection({ url });
	const second = new Connection({ url });

	await advance();
	expect(first.status.peek()).toBe("connected");
	expect(second.status.peek()).toBe("connected");
	expect(dials.count()).toBe(1);
	expect(second.origin.peek()).toBe(first.origin.peek());

	// One handle leaving doesn't disturb the other.
	first.close();
	await advance(linger);
	expect(second.status.peek()).toBe("connected");

	second.close();
});

test("redial hands over the shared session while retry leaves it alone", async () => {
	const dials = stubTransports();
	const first = new Connection({ url });
	const second = new Connection({ url });
	await advance(1000);
	const origin = second.origin.peek();
	first.retry();
	await advance();
	expect(dials.count()).toBe(1);
	first.redial();
	first.redial();
	await advance();
	expect(dials.count()).toBe(2);
	expect(second.status.peek()).toBe("connected");
	expect(second.origin.peek()).toBe(origin);
	first.close();
	first.redial();
	await advance(1000);
	expect(dials.count()).toBe(2);
	second.close();
});

test("urlAuth: false is the default carrier, so it shares; true needs a private loop", async () => {
	const dials = stubTransports();

	const first = new Connection({ url, urlAuth: false });
	const second = new Connection({ url, share: true });
	await advance();
	expect(dials.count()).toBe(1);
	expect(second.origin.peek()).toBe(first.origin.peek());

	// @ts-expect-error Explicit sharing forbids even a default-valued private option.
	expect(() => new Connection({ url, share: true, urlAuth: false })).toThrow("urlAuth cannot be shared");

	first.close();
	second.close();
});

test("one Dials serves one connection", () => {
	const dials = new Connection.Dials();
	// A config the connection rejects leaves them free.
	expect(() => new Connection({ tokens: dials, enabled: false, backoff: { healthy: Duration.ZERO } })).toThrow();
	const first = new Connection({ tokens: dials, enabled: false });
	// Even once the first closed: its answerer would sign for the other's dials.
	first.close();
	expect(() => new Connection({ tokens: dials, enabled: false })).toThrow(
		"these dials already serve another connection",
	);
});

test("the connection closes after the last handle and the linger window", async () => {
	const dials = stubTransports();

	const handle = new Connection({ url });
	await advance();
	expect(handle.status.peek()).toBe("connected");
	const origin = handle.origin.peek();

	handle.close();
	// Idempotent: a double close must not double-release.
	handle.close();

	await advance(linger);
	expect(origin?.closed.peek()).not.toBeUndefined();

	// The next handle dials fresh.
	const next = new Connection({ url });
	await advance();
	expect(next.status.peek()).toBe("connected");
	expect(dials.count()).toBe(2);
	next.close();
});

test("a handle taken within the linger window reuses the warm connection", async () => {
	const dials = stubTransports();

	const first = new Connection({ url });
	await advance();
	expect(first.status.peek()).toBe("connected");
	const origin = first.origin.peek();
	first.close();

	const second = new Connection({ url });
	await advance();
	expect(second.origin.peek()).toBeDefined();
	expect(dials.count()).toBe(1);
	expect(second.origin.peek()).toBe(origin);
	second.close();
});

test("rejoining cancels expiry and the last release starts a fresh two-second window", async () => {
	stubTransports();

	const first = new Connection({ url });
	await advance();
	const origin = first.origin.peek();
	first.close();
	await advance(1999);
	expect(origin?.closed.peek()).toBeUndefined();

	const second = new Connection({ url });
	await advance();
	expect(second.origin.peek()).toBe(origin);
	await advance(1);
	expect(origin?.closed.peek()).toBeUndefined();

	second.close();
	await advance(1999);
	expect(origin?.closed.peek()).toBeUndefined();
	await advance(1);
	expect(origin?.closed.peek()).not.toBeUndefined();
});

test("disabling a handle releases its share", async () => {
	stubTransports();

	const toggled = new Connection({ url });
	const steady = new Connection({ url });
	await advance();
	expect(toggled.status.peek()).toBe("connected");

	toggled.enabled.set(false);
	await advance();
	expect(toggled.origin.peek()).toBeUndefined();
	expect(toggled.status.peek()).not.toBe("connected");

	// The steady handle keeps the connection alive through the toggle.
	await advance(linger);
	expect(steady.status.peek()).toBe("connected");

	// Re-enabling rejoins the shared connection.
	toggled.enabled.set(true);
	await advance();
	expect(toggled.status.peek()).toBe("connected");
	expect(toggled.origin.peek()).toBe(steady.origin.peek());

	toggled.close();
	steady.close();
});

test("switching URLs switches origins", async () => {
	const dials = stubTransports();

	const handle = new Connection({ url });
	await advance();
	expect(handle.origin.peek()).toBeDefined();
	const before = handle.origin.peek();

	handle.url.set(new URL("https://example.com/other"));
	await advance();
	expect(handle.origin.peek()).toBeDefined();
	expect(handle.origin.peek()).not.toBe(before);
	expect(dials.count()).toBe(2);

	handle.close();
});

/**
 * Accept each dial until `outage` takes the relay down, after which each dial throws or hangs
 * until `recover`. A URL's first attempt is never retried, so `outage` waits for the handle's
 * session and holds it past the default healthy bar before severing it: the loop then retries
 * with a fresh backoff and retry window, both counting from the outage.
 */
function stubOutage(down: "throw" | "hang") {
	let offline = false;
	let attempts = 0;
	const servers: Promise<{ abort(): void }>[] = [];
	class Hung {
		ready = new Promise<void>(() => {});
		closed = new Promise<void>(() => {});
		close() {}
	}
	globalThis.WebTransport = function StubWebTransport() {
		attempts++;
		if (offline) {
			if (down === "throw") throw new Error("relay is down");
			return new Hung();
		}
		const pair = createMockTransportPair(Lite.ALPN_05);
		servers.push(accept(pair.server, url));
		return pair.client;
	} as unknown as typeof WebTransport;
	return {
		attempts: () => attempts,
		outage: async (handle: Connection) => {
			await advance();
			expect(handle.status.peek()).toBe("connected");
			await advance(1000);
			offline = true;
			(await servers.at(-1))?.abort();
			await advance();
			expect(handle.status.peek()).not.toBe("connected");
		},
		recover: () => {
			offline = false;
		},
	};
}

test("a shared connection outlasts an outage longer than a finite retry window", async () => {
	const relay = stubOutage("throw");

	// Keep the fallback local too, so offline attempts are driven entirely by fake time.
	globalThis.WebSocket = function OfflineWebSocket() {
		throw new Error("relay is down");
	} as unknown as typeof WebSocket;

	const handle = new Connection({ url });
	try {
		await relay.outage(handle);
		// Short of the first redial, which waits at least 50ms.
		await advance(40);
		expect(handle.status.peek()).toBe("disconnected");

		// A pooled connection must recover even after a minute offline.
		await advance(60_000);
		expect(handle.status.peek()).not.toBe("connected");

		relay.recover();
		await advance(10_000);
		expect(handle.status.peek()).toBe("connected");
	} finally {
		handle.close();
	}
});

test("a publish through one handle resolves locally for another", async () => {
	stubTransports();

	const publisher = new Connection({ url });
	const watcher = new Connection({ url });
	await advance();
	expect(publisher.origin.peek()).toBeDefined();

	const origin = publisher.origin.peek();
	if (!origin) throw new Error("expected an origin");
	const broadcast = publish(origin, Path.from("mine"));
	defined(broadcast.createTrack("chat", { timescale: Time.Timescale.MILLI }));

	// Even loopback ranks the local publish against the relay's initial routes.
	const request = watcher.origin.peek()?.request(Path.from("mine"));
	expect(request?.active.peek()).toBeUndefined();
	await advance();
	expect(request?.active.peek()).toBeDefined();
	request?.close();

	broadcast.close();
	publisher.close();
	watcher.close();
});

test("a borrowed connection origin exposes live routes and dynamic serving", async () => {
	stubTransports();
	const handle = new Connection({ url });
	try {
		await advance();
		expect(handle.origin.peek()).toBeDefined();
		const table = handle.origin.peek();
		if (!table) throw new Error("expected an origin");
		const live = table.announced();
		let announcement: unknown;
		void live.next().then((event) => {
			announcement = event;
		});
		const prefix = Path.from("on-demand");
		const route = table.claim(prefix);
		await advance();
		expect(announcement).toMatchObject({ kind: "present", prefix });
		let withdrawal: unknown;
		void live.next().then((event) => {
			withdrawal = event;
		});
		route.close();
		await advance();
		expect(withdrawal).toMatchObject({ kind: "absent", prefix });
		live.close();
	} finally {
		handle.close();
	}
});

test("share: false keeps a private loop and origin", async () => {
	const dials = stubTransports();

	const shared = new Connection({ url });
	const privateLoop = new Connection({ url, share: false });

	await advance();
	expect(shared.status.peek()).toBe("connected");
	expect(privateLoop.status.peek()).toBe("connected");
	expect(dials.count()).toBe(2);
	expect(privateLoop.origin.peek()).not.toBe(shared.origin.peek());

	shared.close();
	privateLoop.close();
});

test("connection-specific options infer a private loop and origin", async () => {
	const dials = stubTransports();
	const origin = new OriginProducer();
	const shared = new Connection({ url });
	try {
		await advance();
		expect(shared.status.peek()).toBe("connected");
		const options = [
			{ webtransport: { congestionControl: "throughput" } },
			{ websocket: false },
			{ backoff: { timeout: null } },
			{ timeout: Duration.millis(10_000) },
			{ publish: origin.consume() },
			{ consume: origin },
		] satisfies Connection.Props[];
		for (const option of options) {
			const handle = new Connection({ url, ...option });
			try {
				await advance();
				expect(handle.status.peek()).toBe("connected");
				expect(handle.origin.peek()).not.toBe(shared.origin.peek());
			} finally {
				handle.close();
			}
		}
		expect(dials.count()).toBe(1 + options.length);
	} finally {
		shared.close();
		origin.close();
	}
});

test("explicit share: true refuses connection-specific options", () => {
	const origin = new OriginProducer();
	try {
		const reject = (props: Connection.Props) => expect(() => new Connection(props)).toThrow(TypeError);
		// @ts-expect-error Caller-owned origins cannot be shared.
		reject({ share: true, consume: origin });
		// @ts-expect-error Caller-owned origins cannot be shared.
		reject({ share: true, publish: origin.consume() });
		// @ts-expect-error Pins apply to a private connection.
		reject({ share: true, webtransport: { serverCertificate: "x" } });
		// @ts-expect-error Disabling a transport changes the race.
		reject({ share: true, websocket: false });
		// @ts-expect-error The credential carrier is private.
		reject({ share: true, urlAuth: true });
		// @ts-expect-error A shared loop owns its backoff.
		reject({ share: true, backoff: { timeout: null } });
		// @ts-expect-error Credentials belong to one handle.
		reject({ share: true, tokens: [] });
		// @ts-expect-error A shared loop owns its deadline.
		reject({ share: true, timeout: null });
		// @ts-expect-error A shared loop owns its redirect policy.
		reject({ share: true, goaway: {} });
		// @ts-expect-error Link cost is private.
		reject({ share: true, cost: 1n });
	} finally {
		origin.close();
	}
});

test("invalid transport options fail before a reconnect loop has a URL", () => {
	// @ts-expect-error At least one transport must be enabled.
	expect(() => new Connection({ websocket: false, webtransport: false })).toThrow(TypeError);
	// @ts-expect-error Use false to disable the fallback.
	expect(() => new Connection({ websocket: { enabled: false } })).toThrow(/pass false to disable websocket/);
	// @ts-expect-error Enabled by default.
	expect(() => new Connection({ webtransport: { enabled: true } })).toThrow(/pass false to disable webtransport/);
});

test("the removed discovery option is refused rather than ignored", async () => {
	const stale = { discovery: false } as never;
	expect(() => new Connection(stale)).toThrow(TypeError);
	expect(() => new Reload(stale)).toThrow(TypeError);
	await expect(connect({ url, ...(stale as object) })).rejects.toThrow(TypeError);
	const pair = createMockTransportPair(Lite.ALPN_05);
	await expect(acceptSession({ transport: pair.server, url, ...(stale as object) })).rejects.toThrow(TypeError);
});

test("a supplied transport cannot enter the reconnect loop", () => {
	expect(() => new Connection({ transport: {} as never })).toThrow(/Connection\.connect/);
});

/** Reject the given URL as unauthorized; any other URL is accepted. */
function stubUnauthorized(stale: URL): { count: () => number } {
	let count = 0;
	const stub = function StubWebTransport(url: string | URL) {
		count++;
		const target = new URL(String(url));
		const pair = createMockTransportPair(Lite.ALPN_05);
		void accept(pair.server, target).then(() => {
			if (target.href === stale.href) {
				pair.server.close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
			}
		});
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
	return { count: () => count };
}

for (const share of [true, false] as const) {
	const opts: Connection.Props = share ? {} : { share: false, websocket: false };

	test(`auth failure then a new URL recovers a ${share ? "shared" : "private"} handle`, async () => {
		const stale = new URL("https://example.com/pool?jwt=stale");
		const fresh = new URL("https://example.com/pool?jwt=fresh");
		const dials = stubUnauthorized(stale);

		const handle = new Connection({ url: stale, ...opts });
		try {
			await advance();
			expect(handle.error.peek()).toBeDefined();
			expect(handle.error.peek()).toBeInstanceOf(SessionError);
			expect((handle.error.peek() as SessionError).code).toBe(SessionCode.Unauthorized);
			expect(handle.closed.peek()).toBeUndefined();

			handle.url.set(fresh);
			await advance();
			expect(handle.status.peek()).toBe("connected");
			expect(handle.error.peek()).toBeUndefined();
			expect(handle.closed.peek()).toBeUndefined();
			expect(dials.count()).toBeGreaterThanOrEqual(2);
		} finally {
			handle.close();
			expect(handle.closed.peek()).toBeNull();
		}
	});

	test(`disable/re-enable after auth retries a ${share ? "shared" : "private"} handle`, async () => {
		const stale = new URL(`https://example.com/pool?jwt=stale-${share}`);
		const dials = stubUnauthorized(stale);

		const handle = new Connection({ url: stale, ...opts });
		try {
			await advance();
			expect(handle.error.peek()).toBeDefined();
			const givenUp = dials.count();
			expect(handle.closed.peek()).toBeUndefined();

			handle.enabled.set(false);
			await advance();
			expect(handle.origin.peek()).toBeUndefined();
			expect(handle.error.peek()).toBeUndefined();
			handle.enabled.set(true);
			await advance();
			expect(dials.count()).toBeGreaterThan(givenUp);
			expect(handle.closed.peek()).toBeUndefined();
		} finally {
			handle.close();
		}
	});

	test(`clearing url after give-up clears error on a ${share ? "shared" : "private"} handle`, async () => {
		const stale = new URL(`https://example.com/pool?jwt=clear-${share}`);
		const dials = stubUnauthorized(stale);

		const handle = new Connection({ url: stale, ...opts });
		try {
			await advance();
			expect(handle.error.peek()).toBeDefined();
			const givenUp = dials.count();

			handle.url.set(undefined);
			await advance();
			expect(handle.origin.peek()).toBeUndefined();
			expect(handle.error.peek()).toBeUndefined();

			handle.url.set(stale);
			await advance();
			expect(dials.count()).toBeGreaterThan(givenUp);
		} finally {
			handle.close();
		}
	});
}

test("exhausted retries then a new URL recovers a private handle", async () => {
	let attempts = 0;
	const stub = function StubWebTransport() {
		attempts++;
		throw new Error("relay is down");
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;

	const handle = new Connection({
		url,
		share: false,
		websocket: false,
		backoff: { initial: Duration.millis(1), multiplier: 1, max: Duration.millis(1), timeout: Duration.millis(1) },
	});
	try {
		await advance(2);
		expect(handle.error.peek()).toBeDefined();
		expect(handle.closed.peek()).toBeUndefined();
		const givenUp = attempts;

		handle.url.set(new URL("https://example.com/other"));
		await advance();
		expect(attempts).toBeGreaterThan(givenUp);
		expect(handle.closed.peek()).toBeUndefined();
	} finally {
		handle.close();
	}
});

test("a private partial backoff keeps the unlimited retry timeout", async () => {
	const relay = stubOutage("throw");

	const handle = new Connection({
		url,
		share: false,
		websocket: false,
		backoff: { initial: Duration.millis(1000), multiplier: 1, max: Duration.millis(1000) },
	});
	try {
		await relay.outage(handle);
		const before = relay.attempts();
		await advance(60_000);
		expect(relay.attempts() - before).toBeGreaterThanOrEqual(3);
		expect(handle.error.peek()).toBeUndefined();
	} finally {
		handle.close();
	}
});

test("a private handle with an explicitly undefined timeout outlasts the outage", async () => {
	const relay = stubOutage("throw");

	// What a caller building options from optional values produces: the undefined means "the
	// default", which for a Connection is to retry for as long as the handle is held.
	const handle = new Connection({
		url,
		share: false,
		websocket: false,
		backoff: { timeout: undefined },
	});
	try {
		await relay.outage(handle);
		const before = relay.attempts();
		// Long enough that any finite fallback window would have given up.
		await advance(60_000);
		expect(relay.attempts() - before).toBeGreaterThan(3);
		expect(handle.error.peek()).toBeUndefined();

		relay.recover();
		await advance(10_000);
		expect(handle.status.peek()).toBe("connected");
	} finally {
		handle.close();
	}
});

test("a closed handle cannot reconnect", async () => {
	const dials = stubTransports();

	const handle = new Connection({ url });
	await advance();
	expect(handle.status.peek()).toBe("connected");
	const abort = new Error("done");
	handle.close(abort);
	expect(handle.closed.peek()).toBe(abort);

	const before = dials.count();
	handle.url.set(new URL("https://example.com/other"));
	handle.enabled.set(false);
	handle.enabled.set(true);
	await advance();
	expect(dials.count()).toBe(before);
});

test("auth eviction lets a later handle dial fresh and the old lease still cleans up", async () => {
	const stale = new URL("https://example.com/pool?jwt=evict");
	const dials = stubUnauthorized(stale);

	const first = new Connection({ url: stale });
	await advance();
	expect(first.error.peek()).toBeDefined();
	const origin = first.origin.peek();
	expect(origin).toBeDefined();
	expect(first.closed.peek()).toBeUndefined();

	const second = new Connection({ url: stale });
	await advance();
	expect(dials.count()).toBeGreaterThanOrEqual(2);
	expect(second.origin.peek()).not.toBe(origin);

	first.close();
	await advance(linger);
	expect(origin?.closed.peek()).not.toBeUndefined();
	expect(second.closed.peek()).toBeUndefined();

	second.close();
});

test("pooled report readers share the transport poll until the last reader leaves", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06, { stats: { bytesSent: 42 } });
	let pulls = 0;
	const stats = pair.client.getStats.bind(pair.client);
	pair.client.getStats = () => {
		pulls++;
		return stats();
	};
	globalThis.WebTransport = function StubWebTransport() {
		void accept(pair.server, url);
		return pair.client;
	} as unknown as typeof WebTransport;
	const first = new Connection({ url });
	const second = new Connection({ url });
	try {
		await advance();
		const setup = pulls;
		await advance(100);
		expect(pulls).toBe(setup);
		const stopFirst = first.sample.subscribe(() => {});
		const stopSecond = second.sample.subscribe(() => {});
		await advance();
		expect(pulls).toBe(setup + 1);
		expect(first.sample.peek()?.bytesSent).toBe(42);
		stopFirst();
		pair.client.stats.bytesSent = 84;
		await advance(100);
		expect(second.sample.peek()?.bytesSent).toBe(84);
		expect(pulls).toBe(setup + 2);
		stopSecond();
		await advance(100);
		expect(second.sample.peek()).toBeUndefined();
		expect(pulls).toBe(setup + 2);
	} finally {
		first.close();
		second.close();
	}
});

test("pooled probe readers share demand and carry it through reconnects", async () => {
	const pairs: ReturnType<typeof createMockTransportPair>[] = [];
	const statsCalls: number[] = [];
	const stub = function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_06, { stats: { estimatedSendRate: 1_000_000 } });
		const index = pairs.length;
		statsCalls.push(0);
		const stats = pair.server.getStats.bind(pair.server);
		pair.server.getStats = () => {
			statsCalls[index]++;
			return stats();
		};
		pairs.push(pair);
		void accept(pair.server, url);
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
	const first = new Connection({ url });
	const second = new Connection({ url });
	let stopFirst = () => {};
	let stopSecond = () => {};
	try {
		await advance();
		expect(pairs[0].client.sendStreams.bidi).toHaveLength(0);
		stopFirst = first.probe.subscribe(() => {});
		stopSecond = second.probe.subscribe(() => {});
		await advance();
		expect(pairs[0].client.sendStreams.bidi).toHaveLength(1);
		stopFirst();
		await advance(100);
		expect(pairs[0].client.sendStreams.bidi).toHaveLength(1);
		// Past the healthy bar, so the close reconnects rather than stopping the URL.
		await advance(1_000);
		pairs[0].server.close({ closeCode: SessionCode.Internal, reason: "reconnect" });
		await advance(2_000);
		expect(pairs).toHaveLength(2);
		expect(pairs[1].client.sendStreams.bidi).toHaveLength(1);
		stopSecond();
		await advance();
		const before = statsCalls[1];
		await advance(500);
		expect(statsCalls[1]).toBe(before);
	} finally {
		stopFirst();
		stopSecond();
		first.close();
		second.close();
		await advance(linger);
	}
});

/**
 * Play a lite-06 peer on `server` that advertises PROBE `Increase`, returning each PROBE
 * target it reads, with 0 for a retraction.
 */
function increasePeer(server: MockTransport): number[] {
	const version = Lite.Version.DRAFT_06;
	const targets: number[] = [];
	const readProbe = async (stream: Stream) => {
		if ((await stream.reader.u53()) !== Lite.StreamId.Probe) return;
		for (;;) {
			const probe = await Lite.Probe.decodeMaybe(stream.reader, version);
			if (!probe) return;
			targets.push(probe.bitrate ?? 0);
		}
	};
	const run = async () => {
		const setup = await Writer.open(server, { version });
		await setup.u53(Lite.DataType.Setup);
		await new Lite.Setup({ probe: Lite.ProbeLevel.Increase }).encode(setup, version);
		setup.close();
		for (;;) {
			const stream = await Stream.accept(server, version);
			if (!stream) return;
			// The session's end ends every read.
			void readProbe(stream).catch(() => {});
		}
	};
	void run().catch(() => {});
	return targets;
}

test("pooled viewers send their summed target to an Increase peer across a reconnect", async () => {
	const peers: { server: MockTransport; targets: number[] }[] = [];
	const stub = function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_06);
		peers.push({ server: pair.server, targets: increasePeer(pair.server) });
		return pair.client;
	};
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
	const first = new Connection({ url });
	const second = new Connection({ url });
	try {
		await advance();
		const one = first.viewers.peek()?.watch(3_000_000);
		const two = second.viewers.peek()?.watch(2_000_000);
		await advance();
		expect(peers).toHaveLength(1);
		expect(peers[0].targets.at(-1)).toBe(5_000_000);

		// Past the healthy bar, so the close reconnects rather than stopping the URL.
		await advance(1_000);
		peers[0].server.close({ closeCode: SessionCode.Internal, reason: "reconnect" });
		await advance(2_000);
		expect(peers).toHaveLength(2);
		expect(peers[1].targets).toEqual([5_000_000]);

		// The new session follows the live handles, not a snapshot of them.
		one?.close();
		await advance();
		expect(peers[1].targets).toEqual([5_000_000, 2_000_000]);
		two?.close();
	} finally {
		first.close();
		second.close();
		await advance(linger);
	}
});

test("a handle's announcements sync with the shared origin", async () => {
	stubTransports();

	const handle = new Connection({ url });
	const watch = handle.wireRoutes();
	expect(watch.synced.peek()).toBe(false);

	await advance();
	expect(handle.status.peek()).toBe("connected");
	// The session's announce request answers after it establishes.
	await advance();
	expect(watch.synced.peek()).toBe(true);

	watch.close();
	handle.close();
});

test("shared connections distinguish ordered versions", async () => {
	const dials = stubTransports();
	const versions = ["moq-lite-07", "moq-lite-06", "moq-lite-05"];
	const first = new Connection({ url, versions, share: true });
	const same = new Connection({ url, versions: [...versions], share: true });
	const reversed = new Connection({ url, versions: [...versions].reverse(), share: true });
	const defaults = new Connection({ url });
	try {
		await advance();
		expect(first.status.peek()).toBe("connected");
		expect(same.origin.peek()).toBe(first.origin.peek());
		expect(reversed.origin.peek()).not.toBe(first.origin.peek());
		expect(defaults.origin.peek()).not.toBe(first.origin.peek());
		expect(dials.count()).toBe(3);
	} finally {
		first.close();
		same.close();
		reversed.close();
		defaults.close();
	}
});

test("a caller cannot mutate acquired versions", async () => {
	const dials = stubTransports();
	const versions = ["moq-lite-07", "moq-lite-05"];
	const first = new Connection({ url, versions });
	versions.reverse();
	const original = new Connection({ url, versions: ["moq-lite-07", "moq-lite-05"] });
	const changed = new Connection({ url, versions });
	try {
		await advance();
		expect(first.origin.peek()).toBe(original.origin.peek());
		expect(changed.origin.peek()).not.toBe(first.origin.peek());
		expect(dials.count()).toBe(2);
	} finally {
		first.close();
		original.close();
		changed.close();
	}
});

/** Answer each dial with the first ALPN it offers, recording every offer. */
function stubOffers(): string[][] {
	const offers: string[][] = [];
	globalThis.WebTransport = function OfferTransport(_address: string | URL, options?: WebTransportOptions) {
		const protocols = [...(options?.protocols ?? [])];
		offers.push(protocols);
		const pair = createMockTransportPair(protocols[0]);
		void accept(pair.server, url);
		return pair.client;
	} as unknown as typeof WebTransport;
	return offers;
}

for (const share of [true, false]) {
	test(`updating versions redials with the new list (share: ${share})`, async () => {
		const offers = stubOffers();
		const versions = new Signal<readonly string[] | undefined>(["moq-lite-05"]);
		const handle = new Connection(share ? { url, versions, share } : { url, versions, share, websocket: false });
		try {
			await advance();
			expect(handle.status.peek()).toBe("connected");
			const origin = handle.origin.peek();

			// An equal list is not a change.
			versions.set(["moq-lite-05"]);
			await advance();
			expect(offers).toEqual([[Lite.ALPN_05]]);

			versions.set(["moq-lite-06"]);
			await advance();
			expect(handle.status.peek()).toBe("connected");
			expect(offers).toEqual([[Lite.ALPN_05], [Lite.ALPN_06]]);
			// A shared handle moves to another pool entry; a private one keeps its own origin.
			if (share) expect(handle.origin.peek()).not.toBe(origin);
			else expect(handle.origin.peek()).toBe(origin);
		} finally {
			handle.close();
		}
	});
}

/** Negotiate `protocols[i]` on dial `i`, returning each dial's server side. */
function stubProtocols(protocols: string[]): WebTransport[] {
	const peers: WebTransport[] = [];
	globalThis.WebTransport = function ProtocolTransport(address: string | URL) {
		const pair = createMockTransportPair(protocols[peers.length]);
		peers.push(pair.server);
		void accept(pair.server, new URL(address));
		return pair.client;
	} as unknown as typeof WebTransport;
	return peers;
}

for (const share of [true, false]) {
	test(`version follows the live session across a reconnect (share: ${share})`, async () => {
		const peers = stubProtocols([Lite.ALPN_05, Lite.ALPN_06]);
		const handle = new Connection(share ? { url, share } : { url, share, websocket: false });
		try {
			expect(handle.version.peek()).toBeUndefined();
			await advance();
			expect(handle.version.peek()).toBe("moq-lite-05");

			// Past the healthy bar, so the close reconnects rather than stopping the URL.
			await advance(1_000);
			peers[0].close({ closeCode: SessionCode.Internal, reason: "reconnect" });
			await advance();
			expect(handle.status.peek()).not.toBe("connected");
			expect(handle.version.peek()).toBeUndefined();

			await advance(2_000);
			expect(handle.version.peek()).toBe("moq-lite-06");

			handle.enabled.set(false);
			await advance();
			expect(handle.version.peek()).toBeUndefined();
		} finally {
			handle.close();
		}
		expect(handle.version.peek()).toBeUndefined();
	});
}

test("version moves straight to the replacement session on a GOAWAY handover", async () => {
	const peers = stubProtocols([Lite.ALPN_06, Lite.ALPN_07]);
	const handle = new Connection({ url });
	const seen: (string | undefined)[] = [];
	try {
		await advance();
		expect(handle.version.peek()).toBe("moq-lite-06");
		const stop = handle.version.subscribe((version) => seen.push(version));
		// Past the immediate-redirect backoff guard.
		await advance(2_000);
		const stream = await Stream.open(peers[0], { version: Lite.Version.DRAFT_06 });
		await stream.writer.u53(Lite.StreamId.Goaway);
		await new Lite.Goaway("https://example.com:5443/pool").encode(stream.writer, Lite.Version.DRAFT_06);
		await advance();
		expect(handle.version.peek()).toBe("moq-lite-07");
		expect(seen).toEqual(["moq-lite-07"]);
		stop();
	} finally {
		handle.close();
	}
});

test("a live version list naming an unknown version fails on error without dialing", async () => {
	const offers = stubOffers();
	const versions = new Signal<readonly string[] | undefined>(["moq-lite-99"]);
	const handle = new Connection({ url, versions });
	try {
		await advance();
		expect(handle.error.peek()).toBeInstanceOf(TypeError);
		expect(handle.origin.peek()).toBeUndefined();
		expect(offers).toHaveLength(0);

		versions.set(["moq-lite-06"]);
		await advance();
		expect(handle.error.peek()).toBeUndefined();
		expect(handle.status.peek()).toBe("connected");
		expect(offers).toEqual([[Lite.ALPN_06]]);
	} finally {
		handle.close();
	}
});

test("GOAWAY keeps version pools distinct at the redirected URL", async () => {
	const moved = new URL("https://example.com:5443/pool");
	const peers: WebTransport[] = [];
	globalThis.WebTransport = function RedirectTransport(address: string | URL) {
		const pair = createMockTransportPair(Lite.ALPN_06);
		peers.push(pair.server);
		void accept(pair.server, new URL(address));
		return pair.client;
	} as unknown as typeof WebTransport;
	const versions = ["moq-lite-07", "moq-lite-06"];
	const first = new Connection({ url, versions });
	const resident = new Connection({ url: moved });
	let joined: Connection | undefined;
	let defaults: Connection | undefined;
	try {
		await advance();
		const origin = first.origin.peek();
		// Exercise a healthy migration after the immediate-redirect backoff guard.
		await advance(2_000);
		const peer = peers[0];
		if (!peer) throw new Error("missing initial peer");
		const stream = await Stream.open(peer, { version: Lite.Version.DRAFT_06 });
		await stream.writer.u53(Lite.StreamId.Goaway);
		await new Lite.Goaway(moved.href).encode(stream.writer, Lite.Version.DRAFT_06);
		await advance();
		joined = new Connection({ url: moved, versions });
		defaults = new Connection({ url: moved });
		await advance();
		expect(joined.status.peek()).toBe("connected");
		expect(joined.origin.peek()).toBe(origin);
		expect(defaults.origin.peek()).toBe(resident.origin.peek());
		expect(defaults.origin.peek()).not.toBe(origin);
		expect(peers).toHaveLength(3);
	} finally {
		first.close();
		resident.close();
		joined?.close();
		defaults?.close();
	}
});

test("a private handle's timeout bounds each attempt", async () => {
	const relay = stubOutage("hang");

	const handle = new Connection({
		url,
		share: false,
		websocket: false,
		timeout: Duration.millis(50),
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
	});
	try {
		await relay.outage(handle);
		const before = relay.attempts();
		// Each hung dial is cut at 50 ms and redialed after the backoff; the default 30 s
		// timeout would still be holding the first.
		await advance(1_000);
		expect(relay.attempts() - before).toBeGreaterThanOrEqual(3);
	} finally {
		handle.close();
	}
});
