import { afterEach, expect, mock, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Session as Qmux, type WebSocketStreamLike } from "@moq/qmux";
import { Effect, type Getter, Signal } from "@moq/signals";
import * as Announce from "../announced.ts";
import { Viewers } from "../bandwidth.ts";
import { useManualClock } from "../clock.test-util.ts";
import { defined } from "../defined.test-util.ts";
import { ConnectTimeout, SessionCode, SessionError, StreamCode, toTransport } from "../error.ts";
import { WireRoute } from "../hop.ts";
import { hooks } from "../internal.ts";
import { AnnounceStream } from "../lite/announce_stream.ts";
import { announceWriter } from "../lite/announce_writer.test-util.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair, frameText, type MockTransport, textFrame, waitFor } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Stream } from "../stream.ts";
import { Timescale } from "../time.ts";
import { wireOf } from "../wire.ts";
import { busy } from "./busy.test-util.ts";
import { Dials } from "./dials.ts";
import { accept } from "./index.ts";
import { Connection } from "./pool.ts";
import { type Backoff, pumpAnnounced, Redirects, Reload, type ReloadProps } from "./reload.ts";
import type { Session } from "./session.ts";

const manual = useManualClock();
afterEach(() => mock.restore());

const ms = Duration.millis;
const url = new URL("https://relay.example/room");

/**
 * How the relay answers a dial: it serves the session, never answers, is unreachable, closes the
 * session with a code before its SETUP, or as `setup` closes one whose handshake waits on it.
 */
type Answer = "serve" | "hang" | "refuse" | { close: SessionCode; setup?: boolean } | { reset: StreamCode };

interface Dial {
	url: URL;
	/** The relay's end of a session it serves. */
	quic?: MockTransport;
	client?: MockTransport;
	server?: Promise<Session>;
	/** The client let go of the dial. */
	closed: boolean;
}

/** What each test replaces, put back by the world's disposal. */
const GLOBALS = ["WebTransport", "WebSocketStream", "window", "document", "navigator"] as const;

/**
 * One page and the one relay it dials, on the manual clock with full jitter: `answer` scripts each
 * dial, and disposal closes every loop and puts the globals back.
 */
function world({
	alpn = Lite.ALPN_06,
	answer = () => "serve",
}: {
	alpn?: string;
	answer?: (dial: number) => Answer;
} = {}) {
	const clock = manual();
	spyOn(Math, "random").mockReturnValue(1);
	spyOn(console, "warn").mockImplementation(() => {});
	const saved = GLOBALS.map((name) => [name, Object.getOwnPropertyDescriptor(globalThis, name)] as const);
	const win = new EventTarget();
	const doc = Object.assign(new EventTarget(), { hidden: false });
	const connection = Object.assign(new EventTarget(), {
		type: "wifi" as string | undefined,
		effectiveType: "4g",
		downlink: 10,
		rtt: 0,
	});
	const nav = { onLine: true, connection };
	const stub = (name: (typeof GLOBALS)[number], value: unknown) =>
		Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });

	const origin = new OriginProducer();
	const seen = new OriginProducer();
	const dials: Dial[] = [];
	const loops: { close(): void }[] = [origin, seen];

	stub("window", win);
	stub("document", doc);
	stub("navigator", nav);
	stub("WebTransport", function StubWebTransport(target: string | URL) {
		const dial: Dial = { url: new URL(target), closed: false };
		const kind = net.answer(dials.push(dial) - 1);
		const closed = () => {
			dial.closed = true;
		};
		if (kind === "hang") {
			return { ready: new Promise(() => {}), closed: new Promise(() => {}), close: closed };
		}
		if (kind === "refuse") {
			const refused = Promise.reject(new Error("unreachable"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close: closed };
		}
		// Without an ALPN the handshake waits for the relay's SETUP on a bidi stream.
		const waits = kind !== "serve" && ("reset" in kind || kind.setup);
		const pair = createMockTransportPair(waits ? "" : alpn);
		void pair.client.closed.then(closed);
		dial.quic = pair.server;
		dial.client = pair.client;
		if (kind === "serve") net.serve(dial);
		else if ("close" in kind) {
			void yieldNow().then(() => pair.server.close({ closeCode: kind.close, reason: "refused" }));
		} else {
			void pair.server.incomingBidirectionalStreams
				.getReader()
				.read()
				.then(({ value }) => value?.writable.abort(toTransport(kind.reset, "reset")));
		}
		return pair.client;
	});

	const net = {
		clock,
		dials,
		win,
		doc,
		nav,
		connection,
		answer,
		/** What the relay publishes, and what it hears of the page's. */
		origin,
		seen,
		stub,
		serve(dial: Dial) {
			dial.server = accept({
				transport: defined(dial.quic),
				url: dial.url,
				publish: origin.consume(),
				consume: seen,
			});
			dial.server.catch(() => {});
		},
		reload(props: ReloadProps = {}): Reload {
			const reload = new Reload({ url, websocket: { enabled: false }, ...props });
			loops.push(reload);
			return reload;
		},
		/** Close `loop` with the world. */
		own<T extends { close(): void }>(loop: T): T {
			loops.push(loop);
			return loop;
		},
		/** Fire the clock timer by timer until `pred` holds, for the milliseconds that took. */
		async until(pred: () => boolean): Promise<number> {
			const start = clock.now();
			for (let fired = 0; ; fired++) {
				for (let i = 0; i < 4 && !pred(); i++) await yieldNow();
				if (pred()) return clock.now().since(start).asMillis();
				if (fired > 5_000) throw new Error("timed out waiting for condition");
				await clock.fire();
			}
		},
		/** Connect, hold the session past the healthy bar, then drop it. */
		async outlive(reload: Reload) {
			await net.until(() => reload.status.peek() === "connected");
			await clock.advance(ms(1000));
			await net.drop(reload);
		},
		/** End the latest session from the relay. */
		async drop(reload: Reload) {
			const session = reload.established.peek();
			(await dials.at(-1)?.server)?.abort();
			for (let i = 0; i < 20 && reload.established.peek() === session; i++) await yieldNow();
			expect(reload.established.peek()).not.toBe(session);
		},
		show(hidden: boolean) {
			doc.hidden = hidden;
			doc.dispatchEvent(new Event("visibilitychange"));
		},
		[Symbol.dispose]() {
			for (const loop of loops.reverse()) loop.close();
			for (const dial of dials) dial.quic?.close();
			for (const [name, descriptor] of saved) {
				if (descriptor) Object.defineProperty(globalThis, name, descriptor);
				else delete (globalThis as Record<string, unknown>)[name];
			}
		},
	};
	return net;
}

/** The paths `routes` has announced and not retracted since, read as they arrive. */
function present(routes: Announce.WireRoutes): Getter<ReadonlySet<Path.Valid>> {
	const paths = new Signal<ReadonlySet<Path.Valid>>(new Set());
	void (async () => {
		for await (const event of routes) {
			const next = new Set(paths.peek());
			if (event.kind === "end" || event.kind === "offline") next.delete(event.prefix);
			else next.add(event.prefix);
			paths.set(next);
		}
	})();
	return paths;
}

/** Tell the peer of `quic` to leave for `uri`, or to reconnect in place when it is empty. */
async function sendGoaway(quic: WebTransport, uri: string) {
	const stream = await Stream.open(quic, { version: Lite.Version.DRAFT_06 });
	await stream.writer.u53(Lite.StreamId.Goaway);
	await new Lite.Goaway(uri).encode(stream.writer, Lite.Version.DRAFT_06);
}

const constant = (delay: number, timeout: Duration | null = null): Backoff => ({
	initial: ms(delay),
	multiplier: 1,
	max: ms(delay),
	timeout,
});

test("diagnostics follow retries on a URL and start fresh when the URL changes", async () => {
	using net = world({ answer: () => "refuse" });
	const connection = net.own(new Connection({ url, websocket: { enabled: false } }));
	const history = connection.diagnostics;
	expect(connection.reconnects.peek()).toBe(0);
	await net.until(() => !!connection.error.peek());
	expect(history.snapshot()).toMatchObject([{ sequence: 1, kind: "connect_failed" }]);
	const seen: number[] = [];
	const stop = connection.reconnects.subscribe((n) => seen.push(n));
	net.answer = () => "serve";
	connection.retry();
	await net.until(() => connection.status.peek() === "connected");
	expect(connection.reconnects.peek()).toBe(1);
	await net.clock.advance(ms(1000));
	defined(net.dials[1].quic).close({ closeCode: SessionCode.Unauthorized, reason: "revoked" });
	await net.until(() => net.dials.length === 3 && connection.status.peek() === "connected");
	expect(connection.reconnects.peek()).toBe(2);
	const closed = history.snapshot().find((e) => e.kind === "session_closed");
	expect(closed).toMatchObject({ sequence: 2, sessionCode: SessionCode.Unauthorized, transport: "webtransport" });
	expect(closed?.reason).toContain("revoked");
	connection.url.set(new URL("https://another.example/"));
	await net.until(() => net.dials.length === 4 && connection.status.peek() === "connected");
	expect(history.snapshot()).toEqual([]);
	expect(connection.reconnects.peek()).toBe(0);
	expect(seen).toEqual([1, 2, 0]);
	stop();
});

test("a stalled stream open reaches diagnostics without sampling stats", async () => {
	using net = world({ alpn: Lite.ALPN_07 });
	const connection = net.own(new Connection({ url, websocket: { enabled: false } }));
	await net.until(() => connection.status.peek() === "connected");
	const client = defined(net.dials[0].client);
	client.createBidirectionalStream = () => new Promise(() => {});
	const broadcast = net.own(defined(connection.consumeBroadcast("room")));
	const track = net.own(broadcast.track("video").subscribe());
	const end = track.recvGroup().catch((err: unknown) => err);
	await net.clock.advance(ms(5000));
	expect(await end).toMatchObject({ name: "StreamCredit" });
	expect(connection.diagnostics.snapshot()).toMatchObject([
		{ sequence: 1, transport: "webtransport", kind: "credit_stall" },
		{ sequence: 1, transport: "webtransport", kind: "request_failed", reason: "subscription 0: StreamCredit" },
	]);
	expect(connection.reconnects.peek()).toBe(0);
});

test("an Announce Stream reset records the protocol violation and its stream code", async () => {
	using net = world({ alpn: Lite.ALPN_07 });
	let writer: ReturnType<typeof announceWriter> | undefined;
	const serve = net.serve;
	net.serve = (dial) => {
		writer = announceWriter(defined(dial.quic));
		serve(dial);
	};
	const connection = net.own(new Connection({ url, websocket: { enabled: false } }));
	const listing = net.own(connection.announced());
	await net.until(() => listing.synced.peek() && connection.status.peek() === "connected");
	defined(writer).reset(StreamCode.DeliveryTimeout);
	await net.until(() => !!connection.failure.peek());
	expect(connection.diagnostics.snapshot().find((e) => e.kind === "session_failed")).toMatchObject({
		sequence: 1,
		sessionCode: SessionCode.ProtocolViolation,
		streamCode: StreamCode.DeliveryTimeout,
		reason: "Announce Stream broke",
	});
});

test("ReloadProps excludes signal, transport, and viewers", () => {
	const viewers = new Viewers();
	// @ts-expect-error signal is not part of ReloadProps
	const signal: ReloadProps = { signal: new AbortController().signal };
	// @ts-expect-error transport is not part of ReloadProps
	const transport: ReloadProps = { transport: {} as WebTransport };
	// @ts-expect-error a reload owns its viewers registry
	const owned: ReloadProps = { viewers };
	expect([signal.enabled, transport.enabled, owned.enabled]).toEqual([undefined, undefined, undefined]);
	viewers.close();
});

test("an equal URL keeps the pending dial, another replaces it, and closing aborts it", async () => {
	using net = world({ answer: () => "hang" });
	const reload = net.reload();
	await net.until(() => net.dials.length === 1);
	reload.url.set(new URL(url));
	await yieldNow();
	expect(net.dials).toHaveLength(1);

	reload.url.set(new URL("https://relay.example/other"));
	await net.until(() => net.dials.length === 2);
	expect(net.dials.map((dial) => dial.closed)).toEqual([true, false]);
	reload.close();
	await yieldNow();
	expect(net.dials.map((dial) => dial.closed)).toEqual([true, true]);
});

test("a URL's first attempt failing stops it until the URL changes", async () => {
	using net = world({ answer: (dial) => (dial === 0 ? "hang" : "serve") });
	// An unbounded window, so only the first-attempt rule can stop it.
	const reload = net.reload({ timeout: ms(30), backoff: constant(10) });
	expect(await net.until(() => reload.error.peek() !== undefined)).toBe(30);
	expect(reload.error.peek()).toBeInstanceOf(ConnectTimeout);
	expect(reload.status.peek()).toBe("disconnected");
	reload.tokens.set(["new"]);
	await net.clock.advance(ms(1000));
	expect(net.dials.map((dial) => dial.closed)).toEqual([true]);

	reload.url.set(new URL("https://relay.example/other"));
	await net.until(() => reload.status.peek() === "connected");
	expect(reload.error.peek()).toBeUndefined();
});

// Only the relay's answer establishes the URL, never the time its session stayed up. A GOAWAY is one.
for (const goaway of [false, true]) {
	test(`an unanswered session ${goaway ? "told to leave migrates" : "that closes stops the URL"}`, async () => {
		using net = world();
		net.serve = () => {};
		const reload = net.reload({ backoff: constant(500) });
		await net.until(() => net.dials.length === 1);
		await net.clock.advance(ms(5000));
		const quic = defined(net.dials[0]?.quic);
		if (goaway) {
			await sendGoaway(quic, "");
			expect(await net.until(() => net.dials.length === 2)).toBe(0);
			// The replacement fails too, but the URL is established now.
			net.dials[1]?.quic?.close();
			expect(await net.until(() => net.dials.length === 3)).toBe(500);
		} else {
			quic.close();
			await net.until(() => reload.error.peek() !== undefined);
			await net.clock.advance(ms(1000));
			expect(net.dials).toHaveLength(1);
		}
	});
}

// The first session outlives the default healthy bar, so the URL retries at all; each later one
// lives 100 ms, so the waits show how `healthy` scores its end and `max` caps the delay, matching
// moq-tokio's `connect.backoff`.
const backoffs: [string, Backoff, number[]][] = [
	["a session short of the default healthy bar escalates", {}, [10, 20, 40]],
	[
		"undefined fields take the defaults, doubling from 200ms to the 5s cap",
		{ initial: undefined, multiplier: undefined, max: undefined },
		[200, 400, 800, 1600, 3200, 5000],
	],
	["a session past the healthy bar resets", { healthy: ms(50) }, [10, 10, 10]],
	["a null max leaves the delay uncapped", { initial: ms(1000), multiplier: 4, max: null }, [1000, 4000, 16000]],
	["a max below initial caps the first delay too", { max: ms(5) }, [5, 5, 5]],
	["a zero max retries at once", { max: Duration.ZERO }, [0, 0, 0]],
	["a multiplier below 1 keeps the delay constant", { multiplier: 0.5 }, [10, 10, 10]],
];
for (const [name, backoff, gaps] of backoffs) {
	test(`backoff: ${name}`, async () => {
		using net = world();
		const reload = net.reload({ backoff: { initial: ms(10), multiplier: 2, max: ms(1000), ...backoff } });
		const waited: number[] = [];
		for (let session = 0; session < gaps.length; session++) {
			await net.until(() => reload.status.peek() === "connected");
			await net.clock.advance(ms(session === 0 ? 1000 : 100));
			await net.drop(reload);
			waited.push(await net.until(() => net.dials.length === session + 2));
		}
		expect(waited).toEqual(gaps);
	});
}

// The delay after the second failure, 1e601 ms, saturates as Rust's Duration does. That wait is
// never fired.
test("backoff: an uncapped delay saturates instead of overflowing", async () => {
	using net = world();
	const failed = spyOn(console, "error");
	const reload = net.reload({ backoff: { initial: ms(10), multiplier: 1e300, max: null } });
	await net.outlive(reload);
	await net.until(() => reload.status.peek() === "connected");
	await net.drop(reload);
	for (let i = 0; i < 10; i++) await yieldNow();
	expect(failed).not.toHaveBeenCalled();
	expect([reload.status.peek(), reload.error.peek()]).toEqual(["disconnected", undefined]);
});

test("backoff: a field with no meaning is refused when the loop is built", () => {
	// A zero bar would count every session as healthy.
	const invalid = [{ healthy: Duration.ZERO }, { multiplier: Number.NaN }, { multiplier: Number.POSITIVE_INFINITY }];
	for (const backoff of invalid)
		expect(() => new Reload({ backoff }), String(Object.keys(backoff))).toThrow(RangeError);
});

// A healthy session ends at 0, then every attempt hangs until its 30 ms connect timeout. The
// window counts from the end of that session, as moq-tokio's does, and no attempt starts past it.
const windows: [string, Backoff, number, number][] = [
	["an attempt under way finishes past the window", { initial: ms(10), timeout: ms(100) }, 120, 3],
	["a wait that reaches the deadline gives up there", { initial: ms(20), timeout: ms(60) }, 60, 1],
	["a zero window gives up when the session ends", { initial: ms(10), timeout: Duration.ZERO }, 0, 0],
];
for (const [name, backoff, gaveUp, hung] of windows) {
	test(`retry window: ${name}`, async () => {
		using net = world({ answer: (dial) => (dial === 0 ? "serve" : "hang") });
		const reload = net.reload({ timeout: ms(30), backoff: { multiplier: 1, max: ms(1000), ...backoff } });
		await net.outlive(reload);
		expect(await net.until(() => reload.error.peek() !== undefined)).toBe(gaveUp);
		// The last failure: a hung attempt's timeout, or the session's own end.
		expect(reload.error.peek() instanceof ConnectTimeout).toBe(hung > 0);
		expect(net.dials.slice(1).map((dial) => dial.closed)).toEqual(Array(hung).fill(true));

		// Giving up does not dispose the loop: re-enabling starts another sequence.
		expect(reload.closed.peek()).toBeUndefined();
		reload.enabled.set(false);
		await yieldNow();
		reload.enabled.set(true);
		await net.until(() => net.dials.length === hung + 2);
	});
}

// A timer that fires late, as after the device slept, gives up instead of dialing past the window.
test("retry window: a backoff that fires past the window gives up", async () => {
	using net = world({ answer: (dial) => (dial === 0 ? "serve" : "hang") });
	const reload = net.reload({ timeout: ms(30), backoff: constant(10, ms(100)) });
	await net.outlive(reload);
	await net.clock.advance(ms(40));
	for (let i = 0; i < 3; i++) await yieldNow();
	expect([net.dials.length, reload.error.peek()]).toEqual([2, undefined]);
	net.clock.jump(ms(200));
	for (let i = 0; i < 3; i++) await yieldNow();
	expect(reload.error.peek()).toBeInstanceOf(ConnectTimeout);
	expect(net.dials).toHaveLength(2);
});

for (const version of [Lite.ALPN_06, Lite.ALPN_04]) {
	test(`retry window: a healthy ${version} replacement starts a fresh one`, async () => {
		using net = world({ alpn: version });
		const reload = net.reload({ versions: [version], backoff: constant(500, ms(5000)) });
		await net.outlive(reload);
		await net.until(() => reload.status.peek() === "connected");
		// Past the deadline the first drop started.
		await net.clock.advance(ms(5000));
		await net.drop(reload);
		expect(await net.until(() => net.dials.length === 3)).toBe(500);
	});
}

// `live` closes a session that connected; `setup` rejects the handshake itself.
for (const setup of [false, true]) {
	const phase = setup ? "setup" : "live";
	const busy: Answer = { close: SessionCode.TooManyRequests, setup };

	test(`a first connect over capacity (${phase}) retries until a slot opens`, async () => {
		using net = world({ answer: (dial) => (dial < 3 ? busy : "serve") });
		const reload = net.reload({ backoff: constant(100) });
		const statuses: string[] = [];
		net.own(new Effect()).watch(reload.status, (status) => statuses.push(status));
		expect(await net.until(() => net.dials.length === 4)).toBe(300);
		await net.until(() => reload.established.peek() !== undefined);
		// No refused session read as connected.
		expect(statuses.indexOf("connected")).toBe(statuses.length - 1);
		expect(reload.error.peek()).toBeUndefined();
	});

	test(`a first connect that stays over capacity (${phase}) stops at the retry window`, async () => {
		using net = world({ answer: () => busy });
		const reload = net.reload({ backoff: constant(100, ms(500)) });
		expect(await net.until(() => reload.error.peek() !== undefined)).toBe(500);
		expect(reload.error.peek()).toMatchObject({ code: SessionCode.TooManyRequests });
	});

	test(`a first connect refused as unauthorized (${phase}) stops, even after one over capacity`, async () => {
		for (const code of [SessionCode.Unauthorized, SessionCode.MalformedAuthToken, SessionCode.Expired]) {
			using net = world({ answer: (dial) => (dial === 0 ? busy : { close: code, setup }) });
			const reload = net.reload({ backoff: constant(100) });
			await net.until(() => reload.error.peek() !== undefined);
			expect(reload.error.peek()).toMatchObject({ code });
			await net.clock.advance(ms(1000));
			expect(net.dials).toHaveLength(2);
		}
	});
}

test("a session refused once its credential was accepted surfaces the code and redials with new tokens", async () => {
	using net = world();
	const reload = net.reload({ tokens: ["old"], versions: [Lite.ALPN_06], backoff: constant(1) });
	await net.until(() => reload.established.peek() !== undefined);
	const session = defined(reload.established.peek());
	// Accepted long before the healthy bar.
	await net.clock.drive(waitFor(wireOf(session).auth.accepted, Boolean));
	defined(net.dials[0]?.quic).close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
	const err = await net.clock.drive(session.closed);
	expect(err).toBeInstanceOf(SessionError);
	expect(err).toMatchObject({ code: SessionCode.Unauthorized });
	reload.tokens.set(["new"]);
	await net.until(() => net.dials.length === 2 && reload.established.peek() !== undefined);
	expect(net.dials.map((dial) => dial.url.searchParams.get("jwt"))).toEqual(["old", "new"]);
	expect(reload.error.peek()).toBeUndefined();
});

// SessionCode.Unauthorized and StreamCode.DeliveryTimeout are both 2, in disjoint registries:
// read off the session table, a SETUP stream's reset would stop the loop for good.
test("a setup stream reset is not mistaken for an unauthorized session", async () => {
	using net = world({ answer: (dial) => (dial === 0 ? "serve" : { reset: StreamCode.DeliveryTimeout }) });
	const reload = net.reload({ backoff: constant(1) });
	await net.outlive(reload);
	await net.until(() => net.dials.length === 4);
	expect(reload.error.peek()).toBeUndefined();
});

test("an ended auth handle gives up instead of retrying", async () => {
	using net = world();
	const reload = net.reload({ backoff: constant(1) });
	await net.until(() => reload.established.peek() !== undefined);
	await net.clock.advance(ms(1000));
	const aborted = new Error("auth handle aborted");
	reload.auth.abort(aborted);
	await net.drop(reload);
	await net.until(() => reload.error.peek() !== undefined);
	expect(reload.error.peek()).toBe(aborted);
	expect(net.dials).toHaveLength(1);
});

test("origins span reconnects: local re-announces, remote re-populates, listings resync", async () => {
	using net = world();
	const [mine, remote] = [net.own(new OriginProducer()), net.own(new OriginProducer())];
	mine.route(Path.from("mine"));
	net.origin.route(Path.from("remote"));
	const reload = net.reload({ publish: mine.consume(), consume: remote, backoff: constant(10) });
	const listing = net.own(remote.wireRoutes());
	const seen = present(listing);
	const heard = present(net.own(net.seen.wireRoutes()));
	const follower = net.own(remote.follow(Path.from("remote")));
	const both = () =>
		listing.synced.peek() && seen.peek().has(Path.from("remote")) && heard.peek().has(Path.from("mine"));

	// Nothing is connected yet, which is not the same as nothing being announced.
	expect(listing.synced.peek()).toBe(false);
	await net.until(both);
	await net.until(() => follower.active.peek() !== undefined);
	const first = follower.active.peek();
	await net.clock.advance(ms(1000));
	await net.drop(reload);
	expect(listing.synced.peek()).toBe(false);
	await net.until(() => net.dials.length === 2 && both());
	await net.until(() => follower.active.peek() !== undefined && follower.active.peek() !== first);
	expect(follower.closed.peek()).toBeUndefined();
});

/** End the Announce Stream of the relay's latest session, which stays up. */
const finishAnnouncing = (net: ReturnType<typeof world>) =>
	net.clock.drive(AnnounceStream.of(defined(net.dials.at(-1)?.quic), Lite.Version.DRAFT_07).finish());

// Each end closes the session and retries through the backoff without restarting the window.
for (const [name, timeout, dials] of [
	["a zero window gives up at the first end", 0, 1],
	["a bounded window is spent, not restarted", 45, 5],
] as const) {
	test(`a relay that keeps finishing announcing is replaced: ${name}`, async () => {
		using net = world({ alpn: Lite.ALPN_07 });
		net.origin.route(Path.from("a"));
		const consume = net.own(new OriginProducer());
		const reload = net.reload({ consume, backoff: constant(10, ms(timeout)) });
		const listing = net.own(consume.wireRoutes());
		present(listing);
		const start = net.clock.now();
		for (let ended = 1; reload.error.peek() === undefined; ended++) {
			expect(ended).toBeLessThan(20);
			await net.clock.drive(waitFor(listing.synced, Boolean));
			await finishAnnouncing(net);
			await net.until(() => reload.error.peek() !== undefined || net.dials.length > ended);
		}
		expect(net.dials).toHaveLength(dials);
		expect(net.clock.now().since(start).asMillis()).toBe(timeout);
		// Each session still delivers what it owes, up to its handover cap.
		expect(net.dials.some((dial) => dial.closed)).toBe(false);
	});
}

// A server closing a lite-07 session resets its Announce Stream first, which says nothing of whether
// the origin ended its routes.
test("a leaving relay's routes go offline unsynced until the next session syncs", async () => {
	using net = world({ alpn: Lite.ALPN_07 });
	const writers: ReturnType<typeof announceWriter>[] = [];
	const serve = net.serve;
	net.serve = (dial) => {
		writers.push(announceWriter(defined(dial.quic)));
		serve(dial);
	};
	net.origin.route(Path.from("a"));
	const consume = net.own(new OriginProducer());
	const reload = net.reload({ consume, backoff: constant(10) });
	const listing = net.own(consume.wireRoutes());
	const routes = present(listing);
	await net.until(() => listing.synced.peek());
	writers[0]?.reset();
	await net.until(() => routes.peek().size === 0);
	expect(listing.synced.peek()).toBe(false);
	await net.drop(reload);
	expect(listing.synced.peek()).toBe(false);
	await net.until(() => listing.synced.peek());
	expect([routes.peek().size, net.dials.length]).toEqual([1, 2]);

	// Stopping the loop leaves nothing to wait for.
	writers[1]?.reset();
	await net.until(() => routes.peek().size === 0);
	reload.close();
	await net.until(() => listing.synced.peek());
});

// A restarting relay may name its replacement and finish announcing in the same turn.
test("a GOAWAY redirect wins over a finished Announce Stream", async () => {
	using net = world({ alpn: Lite.ALPN_07 });
	net.origin.route(Path.from("a"));
	const consume = net.own(new OriginProducer());
	const reload = net.reload({ consume, backoff: constant(10) });
	const listing = net.own(consume.wireRoutes());
	present(listing);
	await net.until(() => listing.synced.peek());
	const session = defined(reload.established.peek());
	const goaway = session.draining as unknown as { set(drain: { uri: string }): void };
	wireOf(session).onPeerLeaving(() => goaway.set({ uri: "https://relay.example:4444/" }));
	await finishAnnouncing(net);
	await net.until(() => net.dials.length === 2);
	expect([net.dials[1]?.url.port, reload.redirect.peek()?.port]).toEqual(["4444", "4444"]);
});

// A session lingering after its relay finished announcing delivers only for the configured URL.
for (const [name, leave] of [
	["a new URL", (reload: Reload) => reload.url.set(new URL("https://other.example/"))],
	["disabling the connection", (reload: Reload) => reload.enabled.set(false)],
] as const) {
	test(`${name} aborts a session lingering after its relay finished announcing`, async () => {
		using net = world({ alpn: Lite.ALPN_07 });
		net.origin.route(Path.from("a"));
		const consume = net.own(new OriginProducer());
		const reload = net.reload({ consume, backoff: constant(10), goaway: { handover: ms(1000) } });
		const listing = net.own(consume.wireRoutes());
		present(listing);
		await net.clock.drive(waitFor(listing.synced, Boolean));
		await finishAnnouncing(net);
		for (let i = 0; i < 10 && reload.established.peek(); i++) await yieldNow();
		expect(net.dials.map((dial) => dial.closed)).toEqual([false]);
		expect(listing.synced.peek()).toBe(false);
		leave(reload);
		for (let i = 0; i < 10; i++) await yieldNow();
		expect(net.dials[0]?.closed).toBe(true);
	});
}

// Leaving a session is ordinary teardown, so an open group holds its close until the deadline and
// a replacement dials at once. A page going away aborts it: nothing would run to finish the drain.
for (const [leaving, hide] of [
	["url", undefined],
	["url", "pagehide"],
	["url", "freeze"],
	["close", undefined],
	["close", "pagehide"],
] as const) {
	test(`leaving by ${leaving} drains the session until ${hide ?? "the close deadline"}`, async () => {
		using net = world();
		const mine = net.own(new OriginProducer());
		const producer = defined(
			mine.route(Path.from("room")).broadcast.createTrack("video", { timescale: Timescale.MILLI }),
		);
		const reload = net.reload({ publish: mine.consume() });
		await net.until(() => reload.status.peek() === "connected");
		const remote = net.own(wireOf(await defined(net.dials[0]?.server)).consume(Path.from("room")));
		const track = net.own(remote.track("video").subscribe().ordered());
		hooks.appendNext(producer).writeFrame(textFrame("live"));
		expect(await (await track.nextGroup())?.readFrame().then(frameText)).toBe("live");

		if (leaving === "url") {
			reload.url.set(new URL("https://relay.example/b"));
			for (let i = 0; i < 20 && reload.status.peek() !== "connected"; i++) await yieldNow();
			for (let i = 0; i < 20 && net.dials.length < 2; i++) await yieldNow();
			expect(net.dials).toHaveLength(2);
		} else reload.close();
		await net.clock.advance(ms(999));
		expect(net.dials[0]?.closed).toBe(false);
		if (hide === "pagehide") net.win.dispatchEvent(new Event("pagehide"));
		else if (hide === "freeze") net.doc.dispatchEvent(new Event("freeze"));
		else await net.clock.advance(ms(1));
		for (let i = 0; i < 20 && !net.dials[0]?.closed; i++) await yieldNow();
		expect(net.dials[0]?.closed).toBe(true);
	});
}

test("page: a frozen page suspends until it is visible, keeping the URL established", async () => {
	// The first redial fails, which would stop a URL that had never connected.
	using net = world({ answer: (dial) => (dial === 1 ? "refuse" : "serve") });
	const reload = net.reload({ backoff: constant(100) });
	await net.until(() => reload.status.peek() === "connected");
	net.doc.hidden = true;
	net.doc.dispatchEvent(new Event("freeze"));
	await net.until(() => net.dials[0]?.closed === true);
	expect(reload.status.peek()).toBe("disconnected");

	// `resume` goes from frozen to hidden, and `online` says nothing of the page: neither redials.
	net.doc.dispatchEvent(new Event("resume"));
	net.win.dispatchEvent(new Event("online"));
	await net.clock.advance(ms(500));
	expect(net.dials).toHaveLength(1);
	net.show(false);
	await net.until(() => reload.status.peek() === "connected");
	expect(net.dials).toHaveLength(3);

	// A page already visible needs no more than `resume`.
	net.doc.dispatchEvent(new Event("freeze"));
	await net.until(() => reload.status.peek() === "disconnected");
	net.doc.dispatchEvent(new Event("resume"));
	expect(await net.until(() => reload.status.peek() === "connected")).toBe(0);
});

test("page: hiding keeps a dial under way, and freezing aborts it", async () => {
	using net = world({ answer: (dial) => (dial === 0 ? "hang" : "serve") });
	const reload = net.reload();
	await net.until(() => net.dials.length === 1);
	net.show(true);
	net.show(false);
	for (let i = 0; i < 5; i++) await yieldNow();
	expect(net.dials.map((dial) => dial.closed)).toEqual([false]);

	net.doc.dispatchEvent(new Event("freeze"));
	await net.until(() => net.dials[0]?.closed === true);
	net.show(false);
	await net.until(() => reload.status.peek() === "connected");
	expect(net.dials).toHaveLength(2);
});

test("page: returning wakes a pending backoff and hands over a live session", async () => {
	for (const wake of ["online", "visibilitychange"] as const) {
		using net = world();
		const reload = net.reload({ backoff: { ...constant(10_000), healthy: ms(1000) } });
		const fire = () => (wake === "online" ? net.win : net.doc).dispatchEvent(new Event(wake));
		await net.outlive(reload);
		await net.clock.advance(ms(10));
		expect(net.dials).toHaveLength(1);
		fire();
		expect(await net.until(() => reload.status.peek() === "connected")).toBe(0);
		const session = reload.established.peek();
		fire();
		if (wake === "online") {
			await net.until(() => net.dials[1]?.closed === true);
			expect(net.dials).toHaveLength(3);
			expect(reload.status.peek()).toBe("connected");
			expect(reload.established.peek()).not.toBe(session);
		} else {
			for (let i = 0; i < 5; i++) await yieldNow();
			expect(net.dials).toHaveLength(2);
			expect(reload.established.peek()).toBe(session);
		}
	}
});

test("page: online restarts a hanging dial within the retry window, and nothing past it", async () => {
	using net = world({ answer: (dial) => (dial === 0 ? "serve" : "hang") });
	const reload = net.reload({ backoff: constant(100, ms(5000)) });
	await net.outlive(reload);
	await net.until(() => net.dials.length === 2);
	net.win.dispatchEvent(new Event("online"));
	expect(await net.until(() => net.dials.length === 3)).toBe(0);
	expect(net.dials[1]?.closed).toBe(true);
	await net.clock.advance(ms(5000));
	const dialed = net.dials.length;
	net.win.dispatchEvent(new Event("online"));
	for (let i = 0; i < 5; i++) await yieldNow();
	expect(net.dials).toHaveLength(dialed);
});

test("network interface changes hand over a live session, while transport metrics do not", async () => {
	using net = world();
	const reload = net.reload();
	await net.until(() => reload.status.peek() === "connected");

	net.connection.downlink = 1;
	net.connection.rtt = 250;
	net.connection.effectiveType = "3g";
	net.connection.dispatchEvent(new Event("change"));
	await net.clock.advance(ms(1000));
	expect(net.dials).toHaveLength(1);

	net.connection.type = "cellular";
	net.connection.dispatchEvent(new Event("change"));
	expect(await net.until(() => net.dials[0]?.closed === true)).toBe(0);
	expect(reload.status.peek()).toBe("connected");
	expect(net.dials).toHaveLength(2);
});

test("network interface changes restart a dial and wake a retry backoff", async () => {
	using net = world({ answer: (dial) => (dial === 0 ? "hang" : "serve") });
	const reload = net.reload({ backoff: constant(10_000) });
	await net.until(() => net.dials.length === 1);

	net.connection.type = "cellular";
	net.connection.dispatchEvent(new Event("change"));
	await net.until(() => net.dials.length === 2);
	expect(net.dials[0]?.closed).toBe(true);
	await net.until(() => reload.status.peek() === "connected");

	await net.drop(reload);
	expect(net.dials).toHaveLength(2);
	net.connection.type = "wifi";
	net.connection.dispatchEvent(new Event("change"));
	expect(await net.until(() => reload.status.peek() === "connected")).toBe(0);
	expect(net.dials).toHaveLength(3);
});

test("an offline interface change waits for online before handing over", async () => {
	using net = world();
	const reload = net.reload();
	await net.until(() => reload.status.peek() === "connected");

	net.connection.type = "none";
	net.nav.onLine = false;
	net.connection.dispatchEvent(new Event("change"));
	await net.clock.advance(ms(1000));
	expect(net.dials).toHaveLength(1);

	net.connection.type = "cellular";
	net.nav.onLine = true;
	net.connection.dispatchEvent(new Event("change"));
	await net.until(() => net.dials[0]?.closed === true);
	net.win.dispatchEvent(new Event("online"));
	await net.clock.advance(ms(1000));
	expect(net.dials).toHaveLength(2);
});

test("a network handover signer refusal leaves the serving session in place", async () => {
	using net = world();
	const tokens = net.own(new Dials());
	const reload = net.reload({ tokens });
	defined(await net.clock.drive(tokens.next())).present([]);
	await net.until(() => reload.status.peek() === "connected");
	await net.clock.advance(ms(1000));
	const session = reload.established.peek();
	net.connection.type = "cellular";
	net.connection.dispatchEvent(new Event("change"));
	const refusal = new Error("network still settling");
	defined(await net.clock.drive(tokens.next())).fail(refusal);
	const retry = defined(await net.clock.drive(tokens.next()));
	expect(retry.failure).toBe(refusal);
	expect(reload.error.peek()).toBeUndefined();
	expect(reload.established.peek()).toBe(session);
	expect(reload.status.peek()).toBe("connected");

	retry.present([]);
	await net.until(() => reload.established.peek() !== session && reload.status.peek() === "connected");
});

test("a signer refusal after a peer's GOAWAY stops the connection", async () => {
	using net = world();
	const tokens = net.own(new Dials());
	const reload = net.reload({ tokens });
	defined(await net.clock.drive(tokens.next())).present([]);
	await net.until(() => reload.status.peek() === "connected");
	await net.clock.advance(ms(1000));

	await sendGoaway(defined(net.dials[0]?.quic), "");
	const replacement = defined(await net.clock.drive(tokens.next()));
	expect(reload.status.peek()).toBe("connected");
	const refusal = new Error("signed out");
	replacement.fail(refusal);
	await net.clock.advance(Duration.ZERO);
	expect(reload.error.peek()).toBe(refusal);
	expect(reload.status.peek()).toBe("disconnected");
});

test("a Network Information value without events does not break Reload", () => {
	using net = world();
	net.stub("navigator", { onLine: true, connection: { type: "wifi" } });
	const reload = net.reload({ enabled: false });
	reload.close();
});

test("a second network handover retires a stale predecessor before dialing", async () => {
	using net = world();
	const reload = net.reload({ goaway: { handover: ms(10_000) } });
	await net.until(() => reload.status.peek() === "connected");
	await net.clock.advance(ms(1000));
	const first = defined(reload.established.peek());
	busy(first, net.origin);

	net.connection.type = "cellular";
	net.connection.dispatchEvent(new Event("change"));
	await net.until(() => reload.established.peek() !== first && reload.status.peek() === "connected");
	// The replacement is healthy, but the old reader still holds its ten-second window.
	await net.clock.advance(ms(1000));
	expect(net.dials[0]?.closed).toBe(false);
	const second = defined(reload.established.peek());

	net.connection.type = "wifi";
	net.connection.dispatchEvent(new Event("change"));
	expect(await net.until(() => reload.established.peek() !== second && reload.status.peek() === "connected")).toBe(0);
	expect(net.dials).toHaveLength(3);
});

test("an online transition on Network Information wakes a backoff without window online", async () => {
	using net = world();
	net.connection.type = undefined;
	const reload = net.reload({ backoff: constant(10_000) });
	await net.until(() => reload.status.peek() === "connected");
	await net.drop(reload);
	expect(net.dials).toHaveLength(1);

	net.nav.onLine = false;
	net.win.dispatchEvent(new Event("offline"));
	for (let i = 0; i < 5; i++) await yieldNow();
	expect(net.dials).toHaveLength(1);

	net.nav.onLine = true;
	net.connection.dispatchEvent(new Event("change"));
	expect(await net.until(() => reload.status.peek() === "connected")).toBe(0);
	expect(net.dials).toHaveLength(2);
});

const background = [200, 400, 800, 1_600, 3_200, 6_400, 12_800, 25_600, 30_000, 30_000];
for (const away of ["hidden", "offline"] as const) {
	test(`page: the default backoff caps at 30 s while ${away}, and at 5 s once back`, async () => {
		using net = world({ answer: (dial) => (dial === 0 ? "serve" : "refuse") });
		const reload = net.reload();
		await net.until(() => reload.status.peek() === "connected");
		if (away === "hidden") net.show(true);
		else net.nav.onLine = false;
		await net.outlive(reload);
		const waited: number[] = [];
		for (let dial = 2; dial <= background.length + 1; dial++) {
			waited.push(await net.until(() => net.dials.length === dial));
		}
		expect(waited).toEqual(background);
		for (let i = 0; i < 5; i++) await yieldNow();

		// Coming back wakes the wait; only `online` also starts the delay over.
		net.nav.onLine = true;
		if (away === "hidden") net.show(false);
		else net.win.dispatchEvent(new Event("online"));
		expect(await net.until(() => net.dials.length === 12)).toBe(0);
		expect(await net.until(() => net.dials.length === 13)).toBe(away === "hidden" ? 5_000 : 200);
	});
}

test("page: an explicit backoff.max holds in the background", async () => {
	using net = world({ answer: (dial) => (dial === 0 ? "serve" : "refuse") });
	const reload = net.reload({ backoff: { initial: ms(100), multiplier: 2, max: ms(200), timeout: null } });
	net.show(true);
	net.nav.onLine = false;
	await net.outlive(reload);
	const waited: number[] = [];
	for (const dial of [2, 3, 4]) waited.push(await net.until(() => net.dials.length === dial));
	expect(waited).toEqual([100, 200, 200]);
});

test("page: closing removes every listener", () => {
	using net = world();
	const signals: (AbortSignal | undefined)[] = [];
	const types: string[] = [];
	for (const target of [net.win, net.doc, net.connection]) {
		target.addEventListener = (type: string, _listener: unknown, options?: boolean | AddEventListenerOptions) => {
			types.push(type);
			signals.push(typeof options === "object" ? options.signal : undefined);
		};
	}
	const reload = net.reload({ enabled: false });
	const expected = [
		"pagehide",
		"pageshow",
		"unload",
		"online",
		"offline",
		"freeze",
		"resume",
		"visibilitychange",
		"change",
	];
	expect(types).toEqual(expect.arrayContaining(expected));
	expect(signals.every((signal) => signal?.aborted === false)).toBe(true);
	reload.close();
	expect(signals.every((signal) => signal?.aborted === true)).toBe(true);
});

/**
 * Serve the page's WebSocket dials over an in-memory `WebSocketStream`, which qmux prefers when the
 * platform has one. The relay takes the first subprotocol offered.
 */
function serveWebSocket(net: ReturnType<typeof world>) {
	const servers: { transport: WebTransport; session: Promise<Session> }[] = [];
	net.stub("WebSocketStream", function StubWebSocketStream(target: string, options?: { protocols?: string[] }) {
		const protocol = options?.protocols?.[0] ?? "";
		const up = new TransformStream<Uint8Array | string, Uint8Array | string>();
		const down = new TransformStream<Uint8Array | string, Uint8Array | string>();
		const closed = Promise.withResolvers<{ closeCode: number; reason: string }>();
		const close = () => {
			closed.resolve({ closeCode: 1000, reason: "" });
			up.writable.abort().catch(() => {});
			down.writable.abort().catch(() => {});
		};
		const end = (from: typeof up, to: typeof up): WebSocketStreamLike => ({
			url: target,
			opened: Promise.resolve({ readable: from.readable, writable: to.writable, protocol, extensions: "" }),
			closed: closed.promise,
			close,
		});
		const transport = Qmux.accept(end(up, down), { protocol }) as unknown as WebTransport;
		// The negotiated protocol is known once the socket opens.
		const session = transport.ready.then(() => accept({ transport, url, publish: net.origin.consume() }));
		servers.push({ transport, session });
		return end(down, up);
	});
	return servers;
}

// The fallback probes WebTransport on a backoff and, once it answers, leaves make-before-break: the
// old session drains behind a GOAWAY while the replacement takes over the probe's own session.
test("a WebSocket fallback returns to WebTransport once it is reachable", async () => {
	using net = world({ answer: () => "refuse" });
	const sockets = serveWebSocket(net);
	const statuses: string[] = [];
	// Hosts that fell back are remembered for the page, so this one is its own.
	const reload = net.reload({
		url: new URL("https://fallback.example/"),
		versions: [Lite.ALPN_06],
		websocket: {},
		backoff: { initial: Duration.ZERO },
	});
	net.own(new Effect()).watch(reload.status, (status) => statuses.push(status));
	const transport = () => reload.established.peek()?.transport;
	await net.until(() => transport() === "websocket");
	expect(reload.diagnostics.snapshot()).toMatchObject([{ kind: "fallback", transport: "websocket", sequence: 1 }]);
	await net.clock.advance(ms(70_000));
	expect(reload.reconnects.peek()).toBe(0);
	expect(transport()).toBe("websocket");

	const blocked = net.dials.length;
	net.answer = () => "serve";
	for (let i = 0; i < 80 && transport() !== "webtransport"; i++) await net.clock.advance(ms(1_000));
	expect(transport()).toBe("webtransport");
	expect([net.dials.length - blocked, sockets.length]).toEqual([1, 1]);
	expect(await (await sockets[0]?.session)?.draining).toEqual({ uri: "" });
	expect(statuses).not.toContain("disconnected");
	expect(reload.reconnects.peek()).toBe(1);
	expect(reload.diagnostics.snapshot().some((e) => e.kind === "goaway")).toBe(false);
});

// The fallback's peer may redirect while it drains, which the loop follows once nothing else serves.
for (const [name, held] of [
	["while the probe's handshake fails", false],
	["while its replacement serves, once that closes", true],
] as const) {
	test(`a redirect from the draining WebSocket fallback is followed: ${name}`, async () => {
		using net = world({ answer: () => "refuse" });
		const sockets = serveWebSocket(net);
		const host = `redirect-${held}.example`;
		const reload = net.reload({
			url: new URL(`https://${host}/`),
			versions: [Lite.ALPN_06],
			websocket: {},
			backoff: { initial: ms(held ? 1_000 : 5_000) },
			goaway: { handover: ms(60_000) },
		});
		const transport = () => reload.established.peek()?.transport;
		await net.until(() => transport() === "websocket");
		// A reader keeps the fallback draining rather than closing idle.
		if (held) busy(reload.established.peek(), net.origin);
		const blocked = net.dials.length;
		// The leaving node either serves the probe or closes it before its SETUP.
		net.answer = (dial) => (held || dial > blocked ? "serve" : { close: SessionCode.Internal, setup: true });
		for (let i = 0; i < 20 && net.dials.length === blocked; i++) await net.clock.advance(ms(1_000));
		await net.clock.advance(ms(10));
		expect(transport()).toBe(held ? "webtransport" : "websocket");

		await sendGoaway(defined(sockets[0]).transport, `https://${host}:4444/`);
		await net.clock.advance(ms(10));
		if (held) {
			expect(net.dials).toHaveLength(blocked + 1);
			await net.drop(reload);
		}
		await net.until(() => net.dials.length === blocked + 2);
		expect(net.dials.at(-1)?.url.port).toBe("4444");
	});
}

for (const scheme of ["ws", "wss"]) {
	const target = new URL(`${scheme}://relay.example/room`);

	test(`${scheme}:// never requests a probe credential or dials WebTransport`, async () => {
		using net = world();
		const sockets = serveWebSocket(net);
		const tokens = net.own(new Dials());
		const requests = spyOn(tokens, "request");
		const reload = net.reload({ url: target, websocket: {}, tokens });
		defined(await tokens.next()).present([]);
		await net.until(() => reload.status.peek() === "connected");
		// Pass several probe deadlines while a real QMux session stays connected.
		await net.clock.advance(ms(70_000));
		expect(reload.established.peek()?.transport).toBe("websocket");
		expect(sockets).toHaveLength(1);
		expect(net.dials).toHaveLength(0);
		expect(requests).toHaveBeenCalledTimes(1);
	});

	test(`${scheme}:// with WebSocket disabled fails before asking for credentials`, async () => {
		using net = world();
		const tokens = net.own(new Dials());
		const requests = spyOn(tokens, "request");
		const reload = net.reload({ url: target, websocket: { enabled: false }, tokens });
		await net.clock.advance(Duration.ZERO);
		expect(reload.error.peek()?.message).toContain("WebSocket is disabled");
		expect(requests).not.toHaveBeenCalled();
		expect(net.dials).toHaveLength(0);
	});
}

test("a redirect to a disabled WebSocket returns to the configured HTTPS relay", async () => {
	using net = world();
	const reload = net.reload({ websocket: { enabled: false }, backoff: constant(200) });
	await net.until(() => reload.status.peek() === "connected");
	await net.clock.advance(ms(1_000));
	await sendGoaway(defined(net.dials[0]?.quic), "wss://relay.example:4444/room");
	await net.clock.advance(ms(200));
	expect(reload.redirect.peek()).toBeUndefined();
	expect(net.dials.map((dial) => dial.url.href)).toEqual([url.href, url.href]);
});

for (const scheme of ["https", "ws", "wss"]) {
	test(`WebSocket retries cap at 5 s in the background with ${scheme}:// and no WebTransport dial`, async () => {
		using net = world();
		const sockets = serveWebSocket(net);
		net.show(true);
		const reload = net.reload({
			url: new URL(`${scheme}://relay.example/room`),
			versions: [Lite.ALPN_06],
			webtransport: scheme === "https" ? { enabled: false } : undefined,
			websocket: {},
			backoff: { initial: ms(4_000) },
		});
		for (const [index, gap] of [4_000, 5_000].entries()) {
			await net.until(() => reload.status.peek() === "connected");
			(await sockets[index]?.session)?.abort();
			expect(await net.until(() => sockets.length === index + 2)).toBe(gap);
		}
		expect(net.dials).toHaveLength(0);
	});
}

test("announced refuses a prefix no request can carry up front, before any session exists", () => {
	const connection = new Connection({ enabled: false });
	try {
		expect(() => connection.announced(Path.from("room/*"))).toThrow();
		expect(() => connection.wireRoutes(Path.from(Array(33).fill("a").join("/")))).toThrow();
		expect(() => connection.announced(Path.from("a".repeat(Path.MAX_BYTES + 1)))).toThrow("bytes");
	} finally {
		connection.close();
	}
});

test("a pump owes the retractions of the upstream it replaces", async () => {
	const tick = async () => {
		for (let i = 0; i < 16; i++) await Promise.resolve();
	};
	const producer = new Announce.Producer();
	const consumer = producer.consume();
	const first = new Announce.Producer();
	first.append({ prefix: Path.from("a"), kind: "start", route: WireRoute.default });
	first.synced();
	const upstream = new Signal(first);
	const pump = new Effect((effect) => pumpAnnounced(effect, effect.get(upstream).consume(), producer));
	expect(await consumer.next()).toMatchObject({ prefix: Path.from("a"), kind: "start" });
	const parked = consumer.next();
	await tick();
	expect(consumer.synced.peek()).toBe(true);

	const second = new Announce.Producer();
	second.synced();
	upstream.set(second);
	expect(await parked).toMatchObject({ prefix: Path.from("a"), kind: "offline" });
	await tick();
	expect(consumer.synced.peek()).toBe(false);
	void consumer.next();
	await tick();
	expect(consumer.synced.peek()).toBe(true);

	// A route it owes again unsyncs the pump with it.
	second.behind();
	await tick();
	expect(consumer.synced.peek()).toBe(false);
	pump.close();
	producer.close();
});

test("redirect loop detection catches any cycle in constant memory", () => {
	for (let tail = 0; tail < 4; tail++) {
		for (let cycle = 2; cycle <= 8; cycle++) {
			// `tail` one-way moves, then `cycle` endpoints redirecting around a ring.
			const at = (hop: number) => (hop < tail ? `tail${hop}` : `ring${(hop - tail) % cycle}`);
			const redirects = new Redirects();
			let caught: number | undefined;
			for (let hop = 0; hop < 4 * (tail + cycle); hop++) {
				const loop = redirects.move(at(hop), at(hop + 1));
				if (caught !== undefined) expect(loop, "a caught loop stays caught").toBe(true);
				else if (loop) caught = hop;
			}
			// Never before the run first returns to an endpoint it left.
			expect(caught, `tail ${tail}, cycle ${cycle}`).toBeGreaterThanOrEqual(tail + cycle - 1);
		}
	}
	const redirects = new Redirects();
	for (let hop = 0; hop < 1000; hop++) expect(redirects.move(`a${hop}`, `a${hop + 1}`)).toBe(false);
});
