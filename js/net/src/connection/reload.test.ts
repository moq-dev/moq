import { afterEach, expect, mock, onTestFinished, spyOn, test } from "bun:test";
import { Duration, type Instant, now, yieldNow } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { Session as Qmux, type WebSocketStreamLike } from "@moq/qmux";
import { Effect, type Getter, Signal } from "@moq/signals";
import * as Announce from "../announced.ts";
import { Viewers } from "../bandwidth.ts";
import type { Producer as BroadcastProducer } from "../broadcast.ts";
import { ConnectTimeout, SessionCode, SessionError, StreamCode, toTransport } from "../error.ts";
import { WireRoute } from "../hop.ts";
// Loaded up front: a session imports it on first use, which takes host turns a Manual clock cannot wait out.
import "../ietf/connection.ts";
import { useManualClock } from "../clock.test-util.ts";
import { defined } from "../defined.test-util.ts";
import { ALPN as IetfALPN } from "../ietf/version.ts";
import { hooks } from "../internal.ts";
import { AnnounceStream } from "../lite/announce_stream.ts";
import { announceWriter } from "../lite/announce_writer.test-util.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair, frameText, type MockTransport, settlesWithin, textFrame, waitFor } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Stream } from "../stream.ts";
import { Timescale, Timestamp } from "../time.ts";
import { closeUnwanted } from "../util/announce.ts";
import { wireOf } from "../wire.ts";
import { busy } from "./busy.test-util.ts";
import { type AcceptProps, accept as acceptSession } from "./index.ts";
import { Connection, resetShared } from "./pool.ts";
import { type Backoff, pumpAnnounced, Redirects, Reload, type ReloadProps } from "./reload.ts";
import type { Session } from "./session.ts";

const manual = useManualClock();

afterEach(() => mock.restore());

const realTransport = globalThis.WebTransport;

// Stub `new WebTransport(...)` until the test finishes.
function stubTransport(stub: unknown) {
	globalThis.WebTransport = stub as typeof WebTransport;
	onTestFinished(() => (globalThis.WebTransport = realTransport));
}

// Install mock browser `window`, `document`, and `navigator.onLine` globals for the duration of the test.
function stubPage() {
	const previousWindow = globalThis.window;
	const previousDocument = globalThis.document;
	const previousNavigator = Object.getOwnPropertyDescriptor(globalThis, "navigator");
	const win = new EventTarget();
	const doc = Object.assign(new EventTarget(), { hidden: false });
	const nav = { onLine: true };
	Object.assign(globalThis, { window: win, document: doc });
	Object.defineProperty(globalThis, "navigator", { value: nav, configurable: true, writable: true });
	onTestFinished(() => {
		Object.assign(globalThis, { window: previousWindow, document: previousDocument });
		if (previousNavigator) Object.defineProperty(globalThis, "navigator", previousNavigator);
		else delete (globalThis as { navigator?: unknown }).navigator;
	});
	return { win, doc, nav };
}

function accept(transport: WebTransport, url: URL, props: Omit<AcceptProps, "transport" | "url"> = {}) {
	return acceptSession({ transport, url, ...props });
}

function publish(origin: OriginProducer, path: Path.Valid) {
	const broadcastRoute = origin.route(path);
	const broadcast = broadcastRoute.broadcast;
	return broadcast;
}

async function settle() {
	await yieldNow();
}

test("equivalent URL identities do not restart a pending connection", async () => {
	let connects = 0;

	class PendingWebTransport {
		ready = new Promise<void>(() => {});
		closed = new Promise<void>(() => {});

		constructor() {
			connects++;
		}

		close() {}
	}

	stubTransport(PendingWebTransport);
	const reload = new Reload({
		enabled: true,
		url: new URL("https://example.com/broadcast"),
		websocket: { enabled: false },
	});

	try {
		await settle();
		expect(connects).toBe(1);

		reload.url.set(new URL("https://example.com/broadcast"));
		await settle();
		expect(connects).toBe(1);

		reload.url.set(new URL("https://example.com/other"));
		await settle();
		expect(connects).toBe(2);
	} finally {
		reload.close();
	}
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

test("closing mid-connect aborts the pending attempt", async () => {
	let closes = 0;

	class PendingWebTransport {
		ready = new Promise<void>(() => {});
		closed = new Promise<void>(() => {});

		close() {
			closes++;
		}
	}

	stubTransport(PendingWebTransport);
	const reload = new Reload({
		enabled: true,
		url: new URL("https://example.com/broadcast"),
		websocket: { enabled: false },
	});

	await settle();
	expect(closes).toBe(0);

	reload.close();
	await settle();
	expect(closes).toBe(1);
});

test("a peer that severs immediately keeps escalating the backoff", async () => {
	using clock = manual();
	const url = new URL("https://example.com/");
	let attempts = 0;
	const stub = function StubWebTransport() {
		attempts++;
		const pair = createMockTransportPair(Lite.ALPN_06);
		// Sever the session as soon as the server side finishes the handshake.
		void accept(pair.server, url).then((server) => server.abort());
		return pair.client;
	};
	stubTransport(stub);

	// Every session dies well within `initial`, so the backoff has to keep escalating
	// and the retry window has to expire. Resetting either on each successful connect
	// reconnects forever at the initial delay and never gives up.
	//
	// `initial` sits far above the in-process handshake so a loaded runner can't make a
	// session look healthy, and the tiny timeout gives up after one backoff.
	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: {
			initial: Duration.millis(1000),
			multiplier: 2,
			max: Duration.millis(1000),
			timeout: Duration.millis(1),
		},
	});
	try {
		await clock.drive(waitFor(reload.error, (error) => error !== undefined));
		expect(reload.closed.peek()).toBeUndefined();

		// Giving up this URL does not dispose the loop: a disable/re-enable starts another sequence.
		const givenUp = attempts;
		await settle();
		expect(attempts).toBe(givenUp);

		reload.enabled.set(false);
		await settle();
		reload.enabled.set(true);
		await settle();
		expect(attempts).toBeGreaterThan(givenUp);
	} finally {
		reload.close();
	}
});

test("an explicitly undefined backoff field falls back to its default", async () => {
	using clock = manual();
	const url = new URL("https://example.com/");
	let dials = 0;
	const stub = function StubWebTransport() {
		dials += 1;
		const pair = createMockTransportPair(Lite.ALPN_06);
		void accept(pair.server, url).then((server) => server.abort());
		return pair.client;
	};
	stubTransport(stub);

	// What a caller building options from optional values produces. Spreading this over the
	// defaults would take the undefined as the answer, and a NaN backoff redials as fast as
	// the event loop allows.
	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: undefined, multiplier: undefined, max: undefined, timeout: null },
	});
	try {
		await clock.advance(Duration.millis(40));
		// The default initial delay is 200ms, jittered down to no less than 50ms, so the first
		// retry is still pending.
		expect(dials).toBe(1);
	} finally {
		reload.close();
	}
});

// The paths `routes` has announced and not retracted since, read as they arrive.
function present(routes: Announce.WireRoutes): Getter<ReadonlySet<Path.Valid>> {
	const paths = new Signal<ReadonlySet<Path.Valid>>(new Set());
	void (async () => {
		for await (const event of routes) {
			paths.update((previous) => {
				const next = new Set(previous);
				if (event.kind === "end" || event.kind === "offline") next.delete(event.prefix);
				else next.add(event.prefix);
				return next;
			});
		}
	})();
	return paths;
}

// Polls until `pred` holds, so a regression fails the test instead of hanging it.
async function waitUntil(pred: () => boolean): Promise<void> {
	const deadline = now().saturatingAdd(Duration.millis(1000));
	while (now().le(deadline)) {
		if (pred()) return;
		await settle();
	}
	throw new Error("timed out waiting for condition");
}

test("an offline connection leaves a local preview available", () => {
	const origin = new OriginProducer();
	const reload = new Reload({ consume: origin });
	const path = Path.from("preview");
	const route = origin.route(path);
	const request = origin.request(path);
	try {
		expect(request.active.peek()?.identity).toBe(route.identity);
	} finally {
		request.close();
		route.close();
		reload.close();
		origin.close();
	}
});

test("a connection that gave up holds discovery open but another session can still serve", async () => {
	using clock = manual();
	const url = new URL("https://example.com/");
	const origin = new OriginProducer();
	const server = new OriginProducer();
	const path = Path.from("remote");
	const route = server.route(path);
	const pair = createMockTransportPair(Lite.ALPN_06);
	const accepted = accept(pair.server, url, { publish: server.consume() });
	stubTransport(function Healthy() {
		return pair.client;
	});
	const props = { url, consume: origin, websocket: { enabled: false } };
	const healthy = new Reload(props);
	const watching = origin.wireRoutes();
	present(watching);
	try {
		await clock.drive(waitFor(watching.synced, Boolean));
		stubTransport(function Offline() {
			const failed = createMockTransportPair(Lite.ALPN_06);
			failed.server.close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
			return failed.client;
		});
		const offline = new Reload(props);
		try {
			await clock.drive(waitFor(offline.error, Boolean));
			expect(watching.synced.peek()).toBe(false);
			const missing = origin.request(Path.from("missing"));
			const request = origin.request(path);
			expect(await clock.drive(request.broadcast())).toBeDefined();
			expect(missing.closed.peek()).toBeUndefined();
			offline.close();
			await clock.drive(waitFor(watching.synced, Boolean));
			expect(await clock.drive(missing.closed)).toBeInstanceOf(Error);
			request.close();
			missing.close();
		} finally {
			offline.close();
		}
	} finally {
		watching.close();
		healthy.close();
		origin.close();
		(await accepted).abort();
		route.close();
		server.close();
	}
});

test("a follower follows the reconnect on the same handle", async () => {
	using clock = manual();
	const url = new URL("https://example.com/");

	// Every connect attempt gets a fresh session, whose server publishes the path once the
	// handshake finishes. The client therefore always asks before the broadcast exists.
	const sessions: { abort: () => void }[] = [];
	const published: BroadcastProducer[] = [];
	const clientOrigin = new OriginProducer();
	const stub = function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_06);
		const origin = new OriginProducer();
		void accept(pair.server, url, { publish: origin.consume() }).then((server) => {
			sessions.push(server);
			published.push(publish(origin, Path.from("late")));
		});
		return pair.client;
	};
	stubTransport(stub);

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
		consume: clientOrigin,
	});
	const watched = clientOrigin.follow(Path.from("late"));

	try {
		const first = await clock.drive(waitFor(watched.active, (active) => active !== undefined));

		// The session dies once healthy; the same request follows the next session's announcement.
		await clock.advance(Duration.millis(1000));
		sessions[0]?.abort();
		await clock.drive(waitFor(watched.active, (active) => active !== undefined && active !== first));
		expect(watched.closed.peek()).toBeUndefined();
	} finally {
		watched.close();
		reload.close();
		clientOrigin.close();
		for (const broadcast of published) broadcast.close();
		for (const session of sessions) session.abort();
	}
});

test("an ended auth handle gives up instead of retrying", async () => {
	const url = new URL("https://example.com/");
	const servers: Promise<{ abort(): void }>[] = [];
	const stub = function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	};
	stubTransport(stub);
	using clock = manual();
	// Bounded by task turns rather than wall time, advancing the clock a millisecond per turn
	// so a reconnect, if the loop tried one, would be dialed well within the bound.
	const until = async (done: () => boolean) => {
		for (let i = 0; i < 100 && !done(); i++) {
			await yieldNow();
			await clock.advance(Duration.millis(1));
		}
		expect(done()).toBe(true);
	};

	// An unbounded retry window, so only the ended handle can stop the loop.
	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(1), multiplier: 2, max: Duration.millis(1), timeout: null },
	});
	spyOn(console, "warn").mockImplementation(() => {});
	try {
		await until(() => reload.established.peek() !== undefined);
		await clock.advance(Duration.millis(1000));
		const aborted = new Error("auth handle aborted");
		reload.auth.abort(aborted);
		(await servers[0])?.abort();

		await until(() => reload.error.peek() !== undefined);
		expect(reload.error.peek()).toBe(aborted);
		expect(servers.length).toBe(1);
	} finally {
		reload.close();
	}
});

for (const code of [SessionCode.Unauthorized, SessionCode.MalformedAuthToken, SessionCode.Expired]) {
	test(`a healthy session rejected with ${code} surfaces the code and redials`, async () => {
		using clock = manual();
		const url = new URL("https://example.com/");
		const closes: (Error | null)[] = [];
		let server: MockTransport | undefined;
		const dials = new Signal(0);
		const stub = function StubWebTransport() {
			dials.update((n) => n + 1);
			const pair = createMockTransportPair(Lite.ALPN_06);
			server = pair.server;
			void accept(pair.server, url);
			return pair.client;
		};
		stubTransport(stub);

		const reload = new Reload({
			enabled: true,
			url,
			websocket: { enabled: false },
			backoff: { initial: Duration.millis(1), multiplier: 2, max: Duration.millis(1), timeout: null },
		});
		const watch = new Effect();
		watch.run((effect) => {
			const conn = effect.get(reload.established);
			if (conn) {
				effect.spawn(async () => {
					closes.push(await conn.closed);
				});
			}
		});

		try {
			// Reject at the MoQ layer once the session has been healthy, the way a relay's
			// Request::close does after it has already accepted the transport.
			await clock.drive(waitFor(reload.established, (established) => established !== undefined));
			await clock.advance(Duration.millis(1000));
			server?.close({ closeCode: code, reason: "unauthorized" });
			// The code reaches the app rather than being flattened away, and the loop redials
			// like after any other close instead of judging the error's kind.
			await clock.drive(waitFor(dials, (n) => n >= 2));
			expect(closes.find((e) => e instanceof SessionError)).toBeInstanceOf(SessionError);
			expect((closes.find((e) => e instanceof SessionError) as SessionError).code).toBe(code);
			expect(reload.error.peek()).toBeUndefined();
			expect(reload.closed.peek()).toBeUndefined();
		} finally {
			watch.close();
			reload.close();
		}
	});
}

/**
 * Stub WebTransport for lite-06, which carries the credential in the URL: refuses `refused`
 * once `release` resolves, never having sent the SETUP that would accept it, and accepts any
 * other credential, recording each dialed jwt.
 */
function refusing(refused: string, release: Promise<void>) {
	const dialed = new Signal<readonly (string | null)[]>([]);
	// The server sides of the sessions it accepted.
	const served: MockTransport[] = [];
	const stub = function StubWebTransport(target: string | URL) {
		const jwt = new URL(target).searchParams.get("jwt");
		dialed.update((jwts) => [...jwts, jwt]);
		const pair = createMockTransportPair(Lite.ALPN_06);
		if (jwt === refused) {
			void release.then(() => pair.server.close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" }));
		} else {
			served.push(pair.server);
			void accept(pair.server, new URL(target));
		}
		return pair.client;
	};
	return { dialed, served, stub: stub as unknown as typeof WebTransport };
}

test("a first session refused before its credential is accepted stops the URL, even for replaced tokens", async () => {
	using clock = manual();
	const { promise: release, resolve } = Promise.withResolvers<void>();
	const { dialed, stub } = refusing("old", release);
	stubTransport(stub);

	const tokens = new Signal<readonly string[]>(["old"]);
	const reload = new Reload({
		url: new URL("https://example.com/"),
		versions: ["moq-lite-06"],
		websocket: { enabled: false },
		tokens,
		backoff: { initial: Duration.millis(1), multiplier: 2, max: Duration.millis(1), timeout: null },
	});
	const statuses: string[] = [];
	const unsubscribe = reload.status.subscribe((status) => statuses.push(status));
	try {
		await clock.drive(waitFor(dialed, (dialed) => dialed.length > 0));
		await clock.advance(Duration.millis(10));
		tokens.set(["new"]);
		resolve();
		// The refusal arrives once the session is live, before the server's SETUP, as a relay
		// rejects a token on moq-lite 03 or later, and stops the URL like a failed first attempt.
		const err = await clock.drive(waitFor(reload.error, (error) => error !== undefined));
		expect(err).toBeInstanceOf(SessionError);
		expect((err as SessionError).code).toBe(SessionCode.Unauthorized);
		await clock.advance(Duration.millis(100));
		expect(dialed.peek()).toEqual(["old"]);
		expect(reload.established.peek()).toBeUndefined();
		// The refused session never read as connected.
		expect(statuses).not.toContain("connected");
	} finally {
		unsubscribe();
		reload.close();
	}
});

// `live` closes a session that connected; `setup` rejects the handshake itself, which a `moql`
// dial finishes only once the server answers its SETUP.
for (const phase of ["live", "setup"] as const) {
	// A relay that closes each session with the next of `codes`, then accepts.
	const closing = (codes: SessionCode[]) => {
		const dials = new Signal(0);
		stubTransport(function StubWebTransport(target: string | URL) {
			const code = codes[dials.peek()];
			dials.update((n) => n + 1);
			if (code === undefined) {
				const pair = createMockTransportPair(Lite.ALPN_06);
				void accept(pair.server, new URL(target));
				return pair.client;
			}
			const pair = createMockTransportPair(phase === "live" ? Lite.ALPN_06 : "");
			void settle().then(() => pair.server.close({ closeCode: code, reason: "refused" }));
			return pair.client;
		});
		return dials;
	};
	const busy = SessionCode.TooManyRequests;
	const load = (timeout: Duration | null) =>
		new Reload({
			url: new URL("https://example.com/"),
			websocket: { enabled: false },
			backoff: { initial: Duration.millis(100), multiplier: 1, timeout },
		});

	test(`a first connect over capacity (${phase}) retries until a slot opens`, async () => {
		using clock = manual();
		const dials = closing([busy, busy, busy]);
		const reload = load(null);
		const statuses: string[] = [];
		const unsubscribe = reload.status.subscribe((status) => statuses.push(status));
		try {
			const waited = await elapse(clock, () => dials.peek() === 4);
			// Three jittered waits of 25 to 100 ms each.
			expect(waited).toBeGreaterThanOrEqual(75);
			await clock.drive(waitFor(reload.established, (established) => established !== undefined));
			// No refused session read as connected.
			const refused = statuses.slice(0, statuses.indexOf("connected"));
			expect(refused.filter((status) => status === "connecting")).toHaveLength(4);
			expect(reload.error.peek()).toBeUndefined();
		} finally {
			unsubscribe();
			reload.close();
		}
	});

	test(`a first connect that stays over capacity (${phase}) stops at the retry window`, async () => {
		using clock = manual();
		const dials = closing(Array(100).fill(busy));
		const reload = load(Duration.millis(500));
		try {
			await elapse(clock, () => reload.error.peek() !== undefined);
			expect((reload.error.peek() as SessionError).code).toBe(busy);
			const stopped = dials.peek();
			expect(stopped).toBeGreaterThan(1);
			await clock.advance(Duration.millis(1000));
			expect(dials.peek()).toBe(stopped);
		} finally {
			reload.close();
		}
	});

	for (const name of ["Unauthorized", "MalformedAuthToken", "Expired"] as const) {
		test(`a first connect refused with ${name} (${phase}) stops, even after one over capacity`, async () => {
			using clock = manual();
			const dials = closing([busy, SessionCode[name]]);
			const reload = load(null);
			try {
				await elapse(clock, () => reload.error.peek() !== undefined);
				expect((reload.error.peek() as SessionError).code).toBe(SessionCode[name]);
				await clock.advance(Duration.millis(1000));
				expect(dials.peek()).toBe(2);
			} finally {
				reload.close();
			}
		});
	}
}

test("a first session dropped right after the peer accepted its credential redials", async () => {
	using clock = manual();
	const dials = new Signal(0);
	let first: ReturnType<typeof createMockTransportPair> | undefined;
	const accepted = Promise.withResolvers<void>();
	const stub = function StubWebTransport(target: string | URL) {
		dials.update((n) => n + 1);
		const pair = createMockTransportPair(Lite.ALPN_06);
		first ??= pair;
		void accept(pair.server, new URL(target)).then(() => accepted.resolve());
		return pair.client;
	};
	stubTransport(stub);

	const reload = new Reload({
		url: new URL("https://example.com/"),
		versions: ["moq-lite-06"],
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(1), multiplier: 2, max: Duration.millis(1), timeout: null },
	});
	try {
		const established = await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		await clock.drive(accepted.promise);
		// The server's SETUP accepted the credential, long before the healthy bar.
		await clock.drive(waitFor(wireOf(established as Session).auth.accepted, (yes) => yes));
		first?.server.close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
		await clock.drive(waitFor(dials, (n) => n >= 2));
		expect(reload.error.peek()).toBeUndefined();
	} finally {
		reload.close();
	}
});

test("a refused credential keeps redialing until the tokens change", async () => {
	using clock = manual();
	const { promise: release, resolve } = Promise.withResolvers<void>();
	const { dialed, served, stub } = refusing("old", release);
	stubTransport(stub);

	const tokens = new Signal<readonly string[]>(["ok"]);
	const reload = new Reload({
		url: new URL("https://example.com/"),
		versions: ["moq-lite-06"],
		websocket: { enabled: false },
		tokens,
		backoff: { initial: Duration.millis(1), multiplier: 2, max: Duration.millis(1), timeout: null },
	});
	try {
		// The server's SETUP accepts the first credential, which establishes the URL: until
		// then, a refusal stops it.
		await clock.drive(waitFor(reload.established, (established) => established !== undefined));
		tokens.set(["old"]);
		served[0]?.close({ closeCode: 0, reason: "restart" });
		resolve();
		await clock.drive(waitFor(dialed, (jwts) => jwts.length >= 4));
		expect(
			dialed
				.peek()
				.slice(1)
				.every((jwt) => jwt === "old"),
		).toBe(true);
		expect(reload.error.peek()).toBeUndefined();
		tokens.set(["new"]);
		await clock.drive(waitFor(dialed, (jwts) => jwts.includes("new")));
		await clock.drive(waitFor(reload.established, (established) => established !== undefined));
		expect(reload.error.peek()).toBeUndefined();
	} finally {
		reload.close();
	}
});

test("an unauthorized session close during the first setup stops retrying", async () => {
	const url = new URL("https://example.com/");
	let attempts = 0;
	const stub = function StubWebTransport() {
		attempts++;
		const pair = createMockTransportPair("");
		void (async () => {
			const incoming = pair.server.incomingBidirectionalStreams.getReader();
			const accepted = await incoming.read();
			incoming.releaseLock();
			if (accepted.done) return;

			// Some transports reject the SETUP stream before publishing the close info.
			await accepted.value.writable.abort(toTransport(StreamCode.DeliveryTimeout, "session closing"));
			await settle();
			await settle();
			pair.server.close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
		})();
		return pair.client;
	};
	stubTransport(stub);

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		tokens: ["old"],
		// Unlimited retries prove that `error` settles only because the first attempt failed.
		backoff: { initial: Duration.millis(1), multiplier: 1, max: Duration.millis(1), timeout: null },
	});

	try {
		await waitUntil(() => reload.error.peek() !== undefined);
		const err = reload.error.peek();
		expect(err).toBeInstanceOf(SessionError);
		expect((err as SessionError).code).toBe(SessionCode.Unauthorized);
		expect(attempts).toBe(1);
		expect(reload.closed.peek()).toBeUndefined();

		// New credentials alone do not restart a URL that gave up.
		reload.tokens.set(["new"]);
		for (let i = 0; i < 20; i++) await settle();
		expect(attempts).toBe(1);

		// A new URL starts another sequence on the same loop.
		reload.url.set(new URL("https://example.com/changed"));
		await waitUntil(() => attempts >= 2);
	} finally {
		reload.close();
	}
});

// SessionCode.Unauthorized and StreamCode.DeliveryTimeout are both 2, in registries that are
// disjoint. Reading a stream reset off the session table would call every SETUP-stream reset
// an auth rejection and suppress reconnect for the life of the page.
test("a setup stream reset is not mistaken for an unauthorized session", async () => {
	using clock = manual();
	const url = new URL("https://example.com/");
	const attempts = new Signal(0);
	let dials = 0;
	let first: Promise<{ abort(): void }> | undefined;
	const stub = function StubWebTransport() {
		// The first dial connects and stays up: until then, a failure stops the URL whatever the cause.
		if (dials++ === 0) {
			const pair = createMockTransportPair(Lite.ALPN_06);
			first = accept(pair.server, url);
			return pair.client;
		}
		// No ALPN, so the handshake exchanges SETUP over a bidi stream we can reset.
		const pair = createMockTransportPair("");
		void (async () => {
			const incoming = pair.server.incomingBidirectionalStreams.getReader();
			const accepted = await incoming.read();
			incoming.releaseLock();
			if (accepted.done) return;

			attempts.update((n) => n + 1);
			await accepted.value.writable.abort(toTransport(StreamCode.DeliveryTimeout, "delivery timeout"));
		})();
		return pair.client;
	};
	stubTransport(stub);

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		// Unlimited retries, so a second attempt can only happen because the first failure
		// was treated as retryable rather than terminal.
		backoff: { initial: Duration.millis(1), multiplier: 1, max: Duration.millis(1), timeout: null },
	});

	try {
		await clock.drive(waitFor(reload.established, (established) => established !== undefined));
		await clock.advance(Duration.millis(1000));
		(await first)?.abort();
		await clock.drive(waitFor(attempts, (n) => n >= 2));
		expect(reload.error.peek()).toBeUndefined();
	} finally {
		reload.close();
	}
});

test("origins span reconnects: local re-announces, remote re-populates", async () => {
	using clock = manual();
	const url = new URL("https://example.com/origins");

	// What the client publishes (persistent) and what it discovers (per session).
	const publishOrigin = new OriginProducer();
	const subscribeOrigin = new OriginProducer();
	publish(publishOrigin, Path.from("mine"));

	// Each connect attempt gets a fresh server session that publishes "remote" and records
	// what the client announced to it.
	const servers = new Signal<
		readonly {
			session: { abort: () => void };
			watching: Announce.WireRoutes;
			saw: Getter<ReadonlySet<Path.Valid>>;
		}[]
	>([]);
	const stub = function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_05);
		const saw = new OriginProducer();
		// The server watches everything, so it asks the client for announcements.
		const watching = saw.wireRoutes();
		const serverOrigin = new OriginProducer();
		void accept(pair.server, url, { publish: serverOrigin.consume(), consume: saw }).then((session) => {
			publish(serverOrigin, Path.from("remote"));
			servers.update((list) => [...list, { session, watching, saw: present(watching) }]);
		});
		return pair.client;
	};
	stubTransport(stub);

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
		publish: publishOrigin.consume(),
		consume: subscribeOrigin,
	});
	const reader = subscribeOrigin.consume();
	// A watch held across the reconnect: each session re-opens its announce request.
	const watching = reader.wireRoutes();
	const remote = present(watching);

	try {
		// First session: the server's broadcast lands in the client origin, and the client's
		// publish lands in the server's.
		await clock.drive(waitFor(remote, (paths) => paths.has(Path.from("remote"))));
		const [first] = await clock.drive(waitFor(servers, (list) => list.length > 0));
		await clock.drive(waitFor(first.saw, (paths) => paths.has(Path.from("mine"))));

		// Kill the session once healthy: the remote entry retracts, the local publish stays put.
		await clock.advance(Duration.millis(1000));
		first.session.abort();
		await clock.drive(waitFor(remote, (paths) => !paths.has(Path.from("remote"))));

		// The reconnect re-announces the (untouched) publish and re-populates the table.
		const [, second] = await clock.drive(waitFor(servers, (list) => list.length > 1));
		await clock.drive(waitFor(remote, (paths) => paths.has(Path.from("remote"))));
		await clock.drive(waitFor(second.saw, (paths) => paths.has(Path.from("mine"))));
	} finally {
		watching.close();
		for (const server of servers.peek()) server.watching.close();
		reload.close();
		publishOrigin.close();
		subscribeOrigin.close();
	}
});

// Once enabled, hold the FIN acknowledgement of every group stream `transport` opens, after the
// bytes and FIN reached the peer: a final group whose tail is still in flight.
function holdFins(transport: MockTransport) {
	const reached = Promise.withResolvers<void>();
	const release = Promise.withResolvers<void>();
	let enabled = false;
	const create = transport.createUnidirectionalStream.bind(transport);
	transport.createUnidirectionalStream = async (options) => {
		const writer = (await create(options)).getWriter();
		return new WritableStream<Uint8Array>({
			write: (bytes) => writer.write(bytes),
			abort: (reason) => writer.abort(reason),
			async close() {
				await writer.close();
				if (!enabled) return;
				reached.resolve();
				await release.promise;
			},
		});
	};
	return {
		reached: reached.promise,
		enable: () => {
			enabled = true;
		},
		release: release.resolve,
	};
}

// Releasing the last handle is ordinary teardown, so a track that finished just before keeps its
// final group, whether the session is serving or a predecessor still draining after a GOAWAY.
// A page going away aborts: nothing would run to finish the drain. `linger` is how long after
// `end` the session starts closing: the pool's two-second window, or at once for a private loop.
// `hide` then sends the page away mid-drain, after the loop itself has closed.
const teardowns: Record<
	string,
	{
		drains: boolean;
		goaway: boolean;
		linger: Duration;
		hide?: "pagehide" | "freeze";
		end: (handle: Connection, win: EventTarget, doc: EventTarget) => void;
	}
> = {
	"release of the last handle": {
		drains: true,
		goaway: false,
		linger: Duration.millis(2000),
		end: (handle: Connection) => handle.close(),
	},
	disable: {
		drains: true,
		goaway: false,
		linger: Duration.millis(2000),
		end: (handle: Connection) => handle.enabled.set(false),
	},
	"release after a GOAWAY": {
		drains: true,
		goaway: true,
		linger: Duration.millis(0),
		end: (handle: Connection) => handle.close(),
	},
	pagehide: {
		drains: false,
		goaway: false,
		linger: Duration.millis(0),
		end: (_: Connection, win: EventTarget) => win.dispatchEvent(new Event("pagehide")),
	},
	"pagehide during a release's drain": {
		drains: false,
		goaway: false,
		linger: Duration.millis(2000),
		hide: "pagehide",
		end: (handle: Connection) => handle.close(),
	},
	freeze: {
		drains: false,
		goaway: false,
		linger: Duration.millis(0),
		end: (_: Connection, _win: EventTarget, doc: EventTarget) => doc.dispatchEvent(new Event("freeze")),
	},
	"freeze during a release's drain": {
		drains: false,
		goaway: false,
		linger: Duration.millis(2000),
		hide: "freeze",
		end: (handle: Connection) => handle.close(),
	},
};

for (const [name, teardown] of Object.entries(teardowns)) {
	test(`teardown by ${name} ${teardown.drains ? "drains" : "aborts"} the session`, async () => {
		const { win, doc } = stubPage();
		// The linger and close deadline pass only when the test advances them, so the held FIN
		// can't race the deadline.
		using clock = manual();

		// Only the first session matters: the subscription lives on it.
		const url = new URL("https://example.com/");
		const dials: { server: Promise<Session>; quic: WebTransport }[] = [];
		const fin = { hold: undefined as ReturnType<typeof holdFins> | undefined, closed: false };
		const stub = function StubWebTransport() {
			const pair = createMockTransportPair(Lite.ALPN_06);
			if (dials.length === 0) {
				fin.hold = holdFins(pair.client);
				void pair.client.closed.then(() => {
					fin.closed = true;
				});
			}
			dials.push({ server: accept(pair.server, url), quic: pair.server });
			return pair.client;
		};
		stubTransport(stub);

		// GOAWAY tuning takes a private loop; the rest share the pool, closing when the linger ends.
		const handle = new Connection(
			teardown.goaway
				? { url, backoff: { initial: Duration.millis(0) }, goaway: { handover: Duration.millis(60_000) } }
				: { url },
		);
		await waitUntil(() => handle.origin.peek() !== undefined);
		const origin = handle.origin.peek();
		if (!origin) throw new Error("no origin");
		const broadcastRoute = origin.route(Path.from("room"));
		const broadcast = broadcastRoute.broadcast;
		const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
		await waitUntil(() => dials.length > 0);
		const first = dials[0];
		if (!first) throw new Error("no first dial");
		const server = await first.server;
		const remote = wireOf(server).consume(Path.from("room"));
		const track = remote.track("video").subscribe().ordered();

		try {
			hooks.appendNext(producer).writeFrame(textFrame("first", Timestamp.fromMillis(0)));
			expect(await (await track.nextGroup())?.readFrame().then(frameText)).toBe("first");

			if (teardown.goaway) {
				const stream = await Stream.open(first.quic, { version: Lite.Version.DRAFT_06 });
				await stream.writer.u53(Lite.StreamId.Goaway);
				await new Lite.Goaway("").encode(stream.writer, Lite.Version.DRAFT_06);
				await waitUntil(() => dials.length === 2 && handle.status.peek() === "connected");
			}

			fin.hold?.enable();
			const last = hooks.appendNext(producer);
			last.writeFrame(textFrame("last", Timestamp.fromMillis(1)));
			last.finish();
			producer.finish();
			producer.close();
			teardown.end(handle, win, doc);
			await clock.advance(teardown.linger);
			if (teardown.hide === "pagehide") win.dispatchEvent(new Event("pagehide"));
			else if (teardown.hide === "freeze") doc.dispatchEvent(new Event("freeze"));

			if (teardown.drains) {
				expect(await (await track.nextGroup())?.readFrame().then(frameText)).toBe("last");
				await fin.hold?.reached;
				// Just short of the close deadline, the session still waits for the FIN.
				await clock.advance(Duration.millis(999));
				expect(fin.closed).toBe(false);
				fin.hold?.release();
			}
			await waitUntil(() => fin.closed);
		} finally {
			fin.hold?.release();
			track.close();
			remote.close();
			handle.close();
			resetShared();
			for (const dial of dials) (await dial.server).abort();
			broadcast.close();
		}
	});
}

// A live track holds the old session's close until the deadline. The auth handle backs one
// active session at a time, so the closing one must give it up for the replacement to dial.
// The page going away mid-drain aborts it too, since nothing would run to finish it.
const drainEnds = {
	"the close deadline": (clock: Manual, _win: EventTarget, _doc: EventTarget) => clock.advance(Duration.millis(1000)),
	pagehide: async (_: Manual, win: EventTarget, _doc: EventTarget) => {
		win.dispatchEvent(new Event("pagehide"));
	},
	freeze: async (_: Manual, _win: EventTarget, doc: EventTarget) => {
		doc.dispatchEvent(new Event("freeze"));
	},
};

for (const [name, drainEnd] of Object.entries(drainEnds)) {
	test(`a URL change connects the replacement while the old session drains until ${name}`, async () => {
		const { win, doc } = stubPage();
		using clock = manual();
		const dials: { server: Promise<Session>; closed: boolean }[] = [];
		const stub = function StubWebTransport(dialed: string | URL) {
			const pair = createMockTransportPair(Lite.ALPN_06);
			const dial = { server: accept(pair.server, new URL(dialed)), closed: false };
			void pair.client.closed.then(() => {
				dial.closed = true;
			});
			dials.push(dial);
			return pair.client;
		};
		stubTransport(stub);

		const origin = new OriginProducer();
		const broadcastRoute = origin.route(Path.from("room"));
		const broadcast = broadcastRoute.broadcast;
		const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
		const reload = new Reload({
			url: new URL("https://example.com/a"),
			websocket: { enabled: false },
			publish: origin.consume(),
		});

		await waitUntil(() => dials.length > 0);
		const first = dials[0];
		if (!first) throw new Error("no first dial");
		const remote = wireOf(await first.server).consume(Path.from("room"));
		const track = remote.track("video").subscribe().ordered();
		try {
			// The group stays open, so the old session's drain waits out its deadline.
			hooks.appendNext(producer).writeFrame(textFrame("live"));
			expect(await (await track.nextGroup())?.readFrame().then(frameText)).toBe("live");

			reload.url.set(new URL("https://example.com/b"));
			await waitUntil(() => dials.length === 2 && reload.status.peek() === "connected");
			expect(reload.error.peek()).toBeUndefined();
			expect(dials[0]?.closed).toBe(false);

			await drainEnd(clock, win, doc);
			await waitUntil(() => dials[0]?.closed === true);
		} finally {
			track.close();
			remote.close();
			reload.close();
			for (const dial of dials) (await dial.server).abort();
			producer.finish();
			producer.close();
			broadcast.close();
			origin.close();
		}
	});
}

// Retiring a GOAWAY predecessor early drains it, but never past its handover window.
test("a retired GOAWAY predecessor still closes by its handover cap", async () => {
	using clock = manual();
	const dials: { server: Promise<Session>; quic: WebTransport; closed: boolean }[] = [];
	const stub = function StubWebTransport(dialed: string | URL) {
		const pair = createMockTransportPair(Lite.ALPN_06);
		const dial = { server: accept(pair.server, new URL(dialed)), quic: pair.server, closed: false };
		void pair.client.closed.then(() => {
			dial.closed = true;
		});
		dials.push(dial);
		return pair.client;
	};
	stubTransport(stub);

	const origin = new OriginProducer();
	const broadcastRoute = origin.route(Path.from("room"));
	const broadcast = broadcastRoute.broadcast;
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const reload = new Reload({
		url: new URL("https://example.com/"),
		websocket: { enabled: false },
		publish: origin.consume(),
		backoff: { initial: Duration.millis(0) },
		goaway: { handover: Duration.millis(100) },
	});

	await waitUntil(() => dials.length > 0);
	const first = dials[0];
	if (!first) throw new Error("no first dial");
	const remote = wireOf(await first.server).consume(Path.from("room"));
	const track = remote.track("video").subscribe().ordered();
	try {
		// The group stays open, so a graceful close of the predecessor would wait out its deadline.
		hooks.appendNext(producer).writeFrame(textFrame("live"));
		expect(await (await track.nextGroup())?.readFrame().then(frameText)).toBe("live");

		const stream = await Stream.open(first.quic, { version: Lite.Version.DRAFT_06 });
		await stream.writer.u53(Lite.StreamId.Goaway);
		await new Lite.Goaway("").encode(stream.writer, Lite.Version.DRAFT_06);
		await waitUntil(() => dials.length === 2 && reload.status.peek() === "connected");

		await clock.advance(Duration.millis(90));
		reload.close();
		await clock.advance(Duration.millis(9));
		expect(first.closed).toBe(false);
		await clock.advance(Duration.millis(1));
		await waitUntil(() => first.closed);
	} finally {
		track.close();
		remote.close();
		reload.close();
		for (const dial of dials) (await dial.server).abort();
		producer.finish();
		producer.close();
		broadcast.close();
		origin.close();
	}
});

// A publication only a token's grant covers keeps that grant while the session drains, so
// closing the loop ends the tokens after the drain rather than cutting the final group.
test("closing the loop keeps the tokens until the session drains", async () => {
	using clock = manual();
	const url = new URL("https://example.com/");
	const dials: { server: Promise<Session>; quic: WebTransport }[] = [];
	const fin = { hold: undefined as ReturnType<typeof holdFins> | undefined, closed: false };
	const stub = function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_07);
		fin.hold = holdFins(pair.client);
		void pair.client.closed.then(() => {
			fin.closed = true;
		});
		// The connection's own credential publishes nothing; the token publishes anything.
		const server = accept(pair.server, url);
		void server.then(async (session) => {
			const requests = session.auth.requests();
			for (;;) {
				const request = await requests.next();
				if (!request) break;
				const token = new TextDecoder().decode(request.token);
				request.accept({
					publish: token === "token" ? Path.Prefixes.all() : new Path.Prefixes(),
					subscribe: new Path.Prefixes(),
				});
			}
		});
		dials.push({ server, quic: pair.server });
		return pair.client;
	};
	stubTransport(stub);

	const origin = new OriginProducer();
	const reload = new Reload({ url, websocket: { enabled: false }, publish: origin.consume() });
	await reload.auth.add("token").answered;
	const broadcastRoute = origin.route(Path.from("room"));
	const broadcast = broadcastRoute.broadcast;
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const first = dials[0];
	if (!first) throw new Error("no first dial");
	const remote = wireOf(await first.server).consume(Path.from("room"));
	const track = remote.track("video").subscribe().ordered();
	try {
		hooks.appendNext(producer).writeFrame(textFrame("first", Timestamp.fromMillis(0)));
		expect(await (await track.nextGroup())?.readFrame().then(frameText)).toBe("first");

		fin.hold?.enable();
		const last = hooks.appendNext(producer);
		last.writeFrame(textFrame("last", Timestamp.fromMillis(1)));
		last.finish();
		producer.finish();
		producer.close();
		reload.close();

		expect(await (await track.nextGroup())?.readFrame().then(frameText)).toBe("last");
		await fin.hold?.reached;
		await clock.advance(Duration.millis(999));
		expect(fin.closed).toBe(false);
		fin.hold?.release();
		await waitUntil(() => fin.closed);
	} finally {
		fin.hold?.release();
		track.close();
		remote.close();
		reload.close();
		for (const dial of dials) (await dial.server).abort();
		broadcast.close();
		origin.close();
	}
});

test("closing an announce consumer during upstream teardown does not append retractions", async () => {
	const { Producer } = await import("../announced.ts");
	const upstream = new Producer();
	const producer = new Producer();
	const pump = new Effect((effect) => pumpAnnounced(effect, upstream.consume(), producer));
	const consumer = producer.consume();
	// The same lifecycle as Connection.announced: the last consumer closing closes the producer and its pump.
	closeUnwanted(producer);
	void producer.closed.then(() => pump.close());
	const errors = spyOn(console, "error").mockImplementation(() => {});
	try {
		upstream.append({
			prefix: Path.from("alice/camera.hang"),
			kind: "start",
			route: WireRoute.default,
		});
		await consumer.next();
		upstream.close();
		// Let the upstream read settle, but close before the pump's finally callback runs.
		await Promise.resolve();
		consumer.close();
		await settle();
		expect(producer.closed.peek()).not.toBeUndefined();
		expect(errors.mock.calls).toEqual([]);
	} finally {
		consumer.close();
		pump.close();
		producer.close();
	}
});

test("announced refuses a starred prefix up front, before any session exists", () => {
	const connection = new Connection({ enabled: false });
	try {
		expect(() => connection.announced(Path.from("room/*"))).toThrow();
		expect(() => connection.wireRoutes(Path.from(Array(33).fill("a").join("/")))).toThrow();
		expect(() => connection.announced(Path.from("a".repeat(Path.MAX_BYTES + 1)))).toThrow("bytes");
	} finally {
		connection.close();
	}
});

test("a listing the origin's root pushes past the wire limits ends with why", async () => {
	// Never dialed through: the origin is in place before any session.
	stubTransport(function StubWebTransport() {
		return createMockTransportPair(Lite.ALPN_06).client;
	});
	const origin = new OriginProducer();
	const deepest = origin.scope(Path.from(Array(32).fill("a").join("/")), Path.Prefixes.all());
	const connection = new Connection({
		enabled: true,
		url: new URL("https://example.com/"),
		websocket: { enabled: false },
		consume: deepest,
	});
	try {
		const announced = connection.announced(Path.from("child"));
		await expect(announced.next()).rejects.toThrow("parts");
	} finally {
		connection.close();
		origin.close();
	}
});

/**
 * A watcher on the consume origin syncs only once the session has delivered the
 * server's initial set, exactly on versions that count it (lite-05+, MoQ Active Count), and
 * a reconnect takes it back until the next session's set lands.
 */
test("a watcher syncs with the server's initial set, and again after a reconnect", async () => {
	using clock = manual();
	// Through the consume origin, and through the handle's own stream without one.
	for (const [alpn, viaOrigin] of [
		[Lite.ALPN_06, true],
		[IetfALPN.DRAFT_18, true],
		[Lite.ALPN_06, false],
		[IetfALPN.DRAFT_18, false],
	] as const) {
		const url = new URL("https://example.com/");

		const serverOrigin = new OriginProducer();
		const published = [publish(serverOrigin, Path.from("a")), publish(serverOrigin, Path.from("b"))];
		const sessions: { abort: () => void }[] = [];
		const stub = function StubWebTransport() {
			const pair = createMockTransportPair(alpn);
			void accept(pair.server, url, { publish: serverOrigin.consume() }).then((server) => {
				sessions.push(server);
			});
			return pair.client;
		};
		stubTransport(stub);

		const clientOrigin = new OriginProducer();
		const props = {
			enabled: true,
			url,
			websocket: { enabled: false },
			backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
		};
		const reload = viaOrigin ? new Reload({ ...props, consume: clientOrigin }) : undefined;
		const connection = viaOrigin ? undefined : new Connection({ ...props, share: false });
		const watching = connection ? connection.wireRoutes() : clientOrigin.wireRoutes();
		const seen = new Set<string>();
		void (async () => {
			for await (const event of watching) {
				if (event.kind === "end" || event.kind === "offline") seen.delete(event.prefix);
				else seen.add(event.prefix);
			}
		})();

		try {
			// Nothing is connected yet, which is not the same as nothing being announced.
			expect(watching.synced.peek()).toBe(false);
			await clock.drive(waitFor(watching.synced, (synced) => synced));
			expect([...seen].sort()).toEqual(["a", "b"]);

			await clock.advance(Duration.millis(1000));
			sessions[0]?.abort();
			await clock.drive(waitFor(watching.synced, (synced) => !synced));
			await clock.drive(waitFor(watching.synced, (synced) => synced));
			expect([...seen].sort()).toEqual(["a", "b"]);
		} finally {
			watching.close();
			reload?.close();
			connection?.close();
			clientOrigin.close();
			for (const broadcast of published) broadcast.close();
			serverOrigin.close();
			for (const session of sessions) session.abort();
		}
	}
});

/**
 * A server closing a lite-07 session resets its Announce Stream before its close arrives, so the
 * peer's routes end while the session still serves: the consume origin's listings hold unsynced
 * from that departure until the next session's initial set lands.
 */
test("a leaving relay's routes go offline unsynced until the next session syncs", async () => {
	using clock = manual();
	const url = new URL("https://example.com/");
	const serverOrigin = new OriginProducer();
	const live = publish(serverOrigin, Path.from("a"));
	const sessions: { abort(): void; announce: ReturnType<typeof announceWriter> }[] = [];
	stubTransport(function Relay() {
		const pair = createMockTransportPair(Lite.ALPN_07);
		const announce = announceWriter(pair.server);
		void accept(pair.server, url, { publish: serverOrigin.consume() }).then((session) =>
			sessions.push(Object.assign(session, { announce })),
		);
		return pair.client;
	});
	const origin = new OriginProducer();
	const reload = new Reload({
		url,
		consume: origin,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
	});
	const watching = origin.wireRoutes();
	try {
		expect(await clock.drive(watching.next())).toMatchObject({ prefix: Path.from("a"), kind: "start" });
		const ended = watching.next();
		await clock.drive(waitFor(watching.synced, Boolean));

		defined(sessions.at(-1)).announce.reset();
		expect(await clock.drive(ended)).toMatchObject({ prefix: Path.from("a"), kind: "offline" });
		expect(watching.synced.peek()).toBe(false);

		defined(sessions.at(-1)).abort();
		expect(await clock.drive(watching.next())).toMatchObject({ prefix: Path.from("a"), kind: "start" });
		const parked = watching.next();
		await clock.drive(waitFor(watching.synced, Boolean));
		expect(sessions).toHaveLength(2);
		watching.close();
		expect(await parked).toBeUndefined();
	} finally {
		watching.close();
		reload.close();
		origin.close();
		live.close();
		serverOrigin.close();
		for (const session of sessions) session.abort();
	}
});

/**
 * A lite-07 relay may finish its Announce Stream and keep the session up: the loop closes that
 * session and reconnects, and the consume origin's listings stay unsynced until a replacement serves.
 */
test("a relay that finishes announcing but stays connected is replaced", async () => {
	using clock = manual();
	const url = new URL("https://example.com/");
	const serverOrigin = new OriginProducer();
	const live = publish(serverOrigin, Path.from("a"));
	const servers: MockTransport[] = [];
	stubTransport(function Relay() {
		const pair = createMockTransportPair(Lite.ALPN_07);
		servers.push(pair.server);
		void accept(pair.server, url, { publish: serverOrigin.consume() });
		return pair.client;
	});
	const origin = new OriginProducer();
	const reload = new Reload({
		url,
		consume: origin,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
	});
	const watching = origin.wireRoutes();
	try {
		expect(await clock.drive(watching.next())).toMatchObject({ prefix: Path.from("a"), kind: "start" });
		const ended = watching.next();
		await clock.drive(waitFor(watching.synced, Boolean));
		const first = defined(servers.at(-1));

		await clock.drive(AnnounceStream.of(first, Lite.Version.DRAFT_07).finish());
		expect(await clock.drive(ended)).toMatchObject({ prefix: Path.from("a"), kind: "offline" });
		expect(watching.synced.peek()).toBe(false);
		const missing = origin.request(Path.from("missing"));

		expect(await clock.drive(watching.next())).toMatchObject({ prefix: Path.from("a"), kind: "start" });
		const parked = watching.next();
		await clock.drive(waitFor(watching.synced, Boolean));
		expect(servers).toHaveLength(2);
		expect(await clock.drive(missing.closed)).toBeInstanceOf(Error);
		missing.close();
		watching.close();
		expect(await parked).toBeUndefined();
	} finally {
		watching.close();
		reload.close();
		origin.close();
		live.close();
		serverOrigin.close();
		for (const server of servers) server.close();
	}
});

/**
 * A relay that restarts may send a GOAWAY naming its replacement and finish its Announce Stream
 * together. When both land in the same turn, the redirect still decides where the next dial goes.
 */
test("a GOAWAY redirect wins over a finished Announce Stream in the same turn", async () => {
	using clock = manual();
	spyOn(console, "warn").mockImplementation(() => {});
	const url = new URL("https://relay.example/");
	const elsewhere = new URL("https://relay.example:4444/");
	// A relay opens its Announce Stream once it has something to announce.
	const serverOrigin = new OriginProducer();
	const live = publish(serverOrigin, Path.from("a"));
	const servers: MockTransport[] = [];
	const dialed: string[] = [];
	stubTransport(function Relay(to: string | URL) {
		dialed.push(String(to));
		const pair = createMockTransportPair(Lite.ALPN_07);
		servers.push(pair.server);
		void accept(pair.server, new URL(to), { publish: serverOrigin.consume() });
		return pair.client;
	});
	const origin = new OriginProducer();
	const reload = new Reload({
		url,
		consume: origin,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
	});
	const watching = origin.wireRoutes();
	present(watching);
	try {
		await clock.drive(waitFor(watching.synced, Boolean));
		const session = defined(reload.established.peek());
		// The GOAWAY decodes in the same turn the client reads the FIN, after the loop heard it.
		const goaway = session.draining as unknown as { set(drain: { uri: string }): void };
		wireOf(session).onPeerLeaving(() => goaway.set({ uri: elsewhere.href }));
		await clock.drive(AnnounceStream.of(defined(servers.at(-1)), Lite.Version.DRAFT_07).finish());
		await elapse(clock, () => dialed.length === 2 && reload.established.peek() !== session);
		expect(dialed.map((to) => new URL(to).port)).toEqual(["", elsewhere.port]);
		expect(reload.redirect.peek()?.href).toBe(elsewhere.href);
	} finally {
		watching.close();
		reload.close();
		origin.close();
		live.close();
		serverOrigin.close();
		for (const server of servers) server.close();
	}
});

/**
 * A publisher closing gracefully finishes its Announce Stream before it waits on the tracks it
 * still serves, so the FIN can overtake a direct subscription's last group: the loop reconnects,
 * and the old session still delivers that group and the track's end.
 */
test("a direct subscription still drains after its relay finishes announcing", async () => {
	using clock = manual();
	spyOn(console, "warn").mockImplementation(() => {});
	const url = new URL("https://relay.example/");
	const serverOrigin = new OriginProducer();
	const live = publish(serverOrigin, Path.from("a"));
	const producer = defined(live.createTrack("video", { timescale: Timescale.MILLI }));
	const servers: MockTransport[] = [];
	stubTransport(function Relay() {
		const pair = createMockTransportPair(Lite.ALPN_07);
		servers.push(pair.server);
		void accept(pair.server, url, { publish: serverOrigin.consume() });
		return pair.client;
	});
	const origin = new OriginProducer();
	const reload = new Reload({
		url,
		consume: origin,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
	});
	const watching = origin.wireRoutes();
	present(watching);
	try {
		await clock.drive(waitFor(watching.synced, Boolean));
		const session = defined(reload.established.peek());
		const remote = session.consumeBroadcast(Path.from("a"));
		const track = remote.track("video").subscribe().ordered();
		const frame = (text: string, ms: number) => ({
			payload: new TextEncoder().encode(text),
			timestamp: Timestamp.fromMillis(ms),
		});
		const opening = hooks.appendNext(producer);
		opening.writeFrame(frame("first", 0));
		opening.finish();
		expect(await clock.drive(track.nextGroup().then((group) => group?.readFrame().then(frameText)))).toBe("first");

		await clock.drive(AnnounceStream.of(defined(servers[0]), Lite.Version.DRAFT_07).finish());
		await elapse(clock, () => servers.length === 2 && reload.established.peek() !== undefined);
		expect(reload.established.peek()).not.toBe(session);

		const closing = hooks.appendNext(producer);
		closing.writeFrame(frame("last", 1));
		closing.finish();
		producer.finish();
		expect(await clock.drive(track.nextGroup().then((group) => group?.readFrame().then(frameText)))).toBe("last");
		expect(await clock.drive(track.nextGroup())).toBeUndefined();
		track.close();
		remote.close();
	} finally {
		watching.close();
		reload.close();
		origin.close();
		producer.close();
		live.close();
		serverOrigin.close();
		for (const server of servers) server.close();
	}
});

// Every session's relay finishes its Announce Stream once the client synced its listing. Each end
// closes and retries through the backoff, so the retry window counting from the first dial still
// bounds the run: no end restarts it.
for (const [name, timeout, dials] of [
	["a zero window gives up at the first end", Duration.ZERO, 1],
	// Dials at 0, 10, 20, 30, and 40; the wait after the last reaches the deadline at 45.
	["a bounded window is spent, not restarted", Duration.millis(45), 5],
] as const) {
	test(`retry window: a relay that keeps finishing announcing: ${name}`, async () => {
		using clock = manual();
		spyOn(Math, "random").mockReturnValue(1);
		spyOn(console, "warn").mockImplementation(() => {});
		const url = new URL("https://relay.example/room");
		const serverOrigin = new OriginProducer();
		const live = publish(serverOrigin, Path.from("a"));
		const servers: MockTransport[] = [];
		let closed = 0;
		stubTransport(function Relay() {
			const pair = createMockTransportPair(Lite.ALPN_07);
			servers.push(pair.server);
			void pair.client.closed.then(() => closed++);
			void accept(pair.server, url, { publish: serverOrigin.consume() });
			return pair.client;
		});
		const origin = new OriginProducer();
		const reload = new Reload({
			url,
			consume: origin,
			websocket: { enabled: false },
			backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10), timeout },
		});
		const watching = origin.wireRoutes();
		present(watching);
		const start = clock.now();
		try {
			// Bounded, so a loop that restarts the window on every end fails rather than hangs.
			for (let ended = 0; reload.error.peek() === undefined; ended++) {
				expect(ended).toBeLessThan(20);
				await clock.drive(waitFor(watching.synced, Boolean));
				await clock.drive(AnnounceStream.of(defined(servers[ended]), Lite.Version.DRAFT_07).finish());
				await elapse(clock, () => reload.error.peek() !== undefined || servers.length > ended + 1);
			}
			expect(reload.error.peek()).toBeDefined();
			expect(servers).toHaveLength(dials);
			expect(clock.now().since(start).asMillis()).toBe(timeout.asMillis());
			expect(reload.status.peek()).toBe("disconnected");
			// Giving up on the URL still lets each session deliver what it owes, up to its handover cap.
			await settle();
			expect(closed).toBe(0);
		} finally {
			watching.close();
			reload.close();
			origin.close();
			live.close();
			serverOrigin.close();
			for (const server of servers) server.close();
		}
	});
}

// A session lingering after its relay finished announcing delivers only for the configured URL.
// Leaving that URL aborts each one before its handover cap, so a broadcast started after reaches
// only the replacement, never the relay the loop left.
for (const [name, leave] of [
	["a new URL", (reload: Reload) => reload.url.set(new URL("https://other.example/"))],
	["removing the URL", (reload: Reload) => reload.url.set(undefined)],
	["disabling the connection", (reload: Reload) => reload.enabled.set(false)],
] as const) {
	test(`${name} aborts the sessions lingering after their relay finished announcing`, async () => {
		using clock = manual();
		spyOn(console, "warn").mockImplementation(() => {});
		const url = new URL("https://relay.example/");
		const handover = Duration.millis(1000);
		const serverOrigin = new OriginProducer();
		const live = publish(serverOrigin, Path.from("a"));
		type Relay = { host: string; server: MockTransport; heard: Path.Valid[]; closed: Promise<unknown> };
		const relays: Relay[] = [];
		const sessions: Session[] = [];
		stubTransport(function Relay(to: string | URL) {
			const pair = createMockTransportPair(Lite.ALPN_07);
			const relay: Relay = { host: new URL(to).host, server: pair.server, heard: [], closed: pair.client.closed };
			relays.push(relay);
			// Each relay watches the room before anything ends. The listing fails with its session,
			// which is how most of them end here.
			void accept(pair.server, new URL(to), { publish: serverOrigin.consume() })
				.then(async (session) => {
					sessions.push(session);
					for await (const event of session.announced(Path.from("room"))) {
						if (event.kind === "present") relay.heard.push(event.prefix);
					}
				})
				.catch(() => {});
			return pair.client;
		});
		const origin = new OriginProducer();
		const local = new OriginProducer();
		const reload = new Reload({
			url,
			consume: origin,
			publish: local.consume(),
			websocket: { enabled: false },
			backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
			goaway: { handover },
		});
		const watching = origin.wireRoutes();
		present(watching);
		let fresh: BroadcastProducer | undefined;
		try {
			// Two sessions in turn finish announcing and linger, leaving the loop backing off.
			for (const lingering of [1, 2]) {
				await elapse(clock, () => relays.length === lingering && watching.synced.peek());
				const session = defined(reload.established.peek());
				await clock.drive(AnnounceStream.of(defined(relays.at(-1)).server, Lite.Version.DRAFT_07).finish());
				for (let i = 0; i < 10 && reload.established.peek() === session; i++) await settle();
				expect(reload.established.peek()).toBeUndefined();
			}
			const old = [...relays];
			for (const relay of old) expect(await settlesWithin(relay.closed, clock)).toBe(false);

			// Each closes at the instant the loop leaves, not at its own cap, which for the first
			// session already runs out less than `handover` after the leave.
			leave(reload);
			for (const relay of old) expect(await settlesWithin(relay.closed, clock)).toBe(true);

			fresh = publish(local, Path.from("room/fresh"));
			if (name === "a new URL") {
				await elapse(clock, () => relays.at(-1)?.heard.includes(Path.from("room/fresh")) ?? false);
				expect(relays.map((relay) => relay.host)).toEqual(["relay.example", "relay.example", "other.example"]);
			} else {
				await clock.advance(handover);
				expect(relays).toHaveLength(2);
			}
			for (const relay of old) expect(relay.heard).not.toContain(Path.from("room/fresh"));
		} finally {
			watching.close();
			reload.close();
			fresh?.close();
			origin.close();
			local.close();
			live.close();
			serverOrigin.close();
			for (const session of sessions) session.abort();
		}
	});
}

/** Replacing a synced upstream with one already synced still owes the old routes' ends. */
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
			const label = `tail ${tail}, cycle ${cycle}`;
			expect(caught, label).toBeDefined();
			// Never before the run first returns to an endpoint it left.
			expect(caught, label).toBeGreaterThanOrEqual(tail + cycle - 1);
		}
	}

	const redirects = new Redirects();
	for (let hop = 0; hop < 1000; hop++) expect(redirects.move(`a${hop}`, `a${hop + 1}`)).toBe(false);
});

// Fire the installed Manual clock timer by timer until `pred` holds; returns the Manual time
// that passed, in milliseconds.
async function elapse(clock: Manual, pred: () => boolean): Promise<number> {
	const start = clock.now();
	for (;;) {
		for (let i = 0; i < 3 && !pred(); i++) await settle();
		if (pred()) return clock.now().since(start).asMillis();
		await clock.fire();
	}
}

// Stub WebTransport so each dial either hangs, as one placed on a dead target does, or
// connects to a relay that accepts it, which `drop` severs.
function dialPlan(plan: (dial: number) => "hang" | "ok") {
	const origin = new OriginProducer();
	const servers: Promise<{ abort(): void }>[] = [];
	let dials = 0;
	let hungCloses = 0;
	class Hung {
		ready = new Promise<void>(() => {});
		closed = new Promise<void>(() => {});
		close() {
			hungCloses++;
		}
	}
	stubTransport(function StubWebTransport(target: string | URL) {
		const dial = dials++;
		if (plan(dial) === "hang") return new Hung();
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, new URL(target), { publish: origin.consume() }));
		return pair.client;
	});
	return {
		dials: () => dials,
		hungCloses: () => hungCloses,
		// Sever the latest accepted session from the server.
		drop: async () => (await servers.at(-1))?.abort(),
		restore: () => {
			origin.close();
		},
	};
}

// Connect, hold the session past the default healthy bar, then sever it from the server. A URL's
// first attempt is never retried, so retrying needs a session first; ending a healthy one
// leaves the backoff and the retry window fresh, both counting from the drop.
async function outlive(clock: Manual, reload: Reload, plan: ReturnType<typeof dialPlan>) {
	await waitUntil(() => reload.status.peek() === "connected");
	await clock.advance(Duration.millis(1000));
	await plan.drop();
	await waitUntil(() => reload.status.peek() !== "connected");
}

test("a URL's first attempt failing stops it until the URL changes", async () => {
	using clock = manual();
	spyOn(console, "warn").mockImplementation(() => {});
	const plan = dialPlan((dial) => (dial === 0 ? "hang" : "ok"));
	const reload = new Reload({
		url: new URL("https://relay.example/room"),
		websocket: { enabled: false },
		timeout: Duration.millis(30),
		// An unbounded window and a short backoff, so only the first-attempt rule can stop it.
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10), timeout: null },
	});
	try {
		await waitUntil(() => plan.dials() === 1);
		expect(await elapse(clock, () => reload.error.peek() !== undefined)).toBe(30);
		expect(reload.error.peek()).toBeInstanceOf(ConnectTimeout);
		expect(reload.status.peek()).toBe("disconnected");

		await clock.advance(Duration.millis(1000));
		expect(plan.dials()).toBe(1);
		expect(plan.hungCloses()).toBe(1);

		// A new URL needs its own first session, and dials it.
		reload.url.set(new URL("https://relay.example/other"));
		await waitUntil(() => reload.status.peek() === "connected");
		expect(plan.dials()).toBe(2);
		expect(reload.error.peek()).toBeUndefined();
	} finally {
		reload.close();
		plan.restore();
	}
});

test("an attempt that outlives the connect timeout is retried after the backoff", async () => {
	using clock = manual();
	const url = new URL("https://relay.example/room");
	// Scaled down: the attempt times out before a WebTransport hedge would dial.
	const plan = dialPlan((dial) => (dial === 1 ? "hang" : "ok"));
	const statuses: string[] = [];
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		timeout: Duration.millis(50),
		backoff: { initial: Duration.millis(20), multiplier: 1 },
	});
	const unsubscribe = reload.status.subscribe((status) => statuses.push(status));
	try {
		await outlive(clock, reload, plan);
		await elapse(clock, () => plan.dials() === 2);
		statuses.length = 0;
		const waited = await elapse(clock, () => plan.dials() === 3);
		// The 50 ms timeout, then the backoff with its jitter (5 to 20 ms).
		expect(waited).toBeGreaterThanOrEqual(55);
		expect(waited).toBeLessThanOrEqual(70);
		expect(plan.hungCloses()).toBe(1);

		await waitUntil(() => reload.status.peek() === "connected");
		expect(statuses).toContain("disconnected");
		expect(reload.error.peek()).toBeUndefined();
	} finally {
		unsubscribe();
		reload.close();
		plan.restore();
	}
});

const refusalBackoff = {
	initial: Duration.millis(500),
	multiplier: 1,
	healthy: Duration.millis(1000),
	timeout: Duration.millis(5000),
};

for (const transport of ["webtransport", "websocket"] as const) {
	test(`retry window: slow refusals over ${transport} spend the original window`, async () => {
		using clock = manual();
		spyOn(Math, "random").mockReturnValue(1);
		spyOn(console, "warn").mockImplementation(() => {});
		const url = new URL("https://relay.example/room");
		const servers: WebTransport[] = [];
		function dial(server: WebTransport) {
			servers.push(server);
			// Only the first session gets a SETUP accepting its credential.
			if (servers.length === 1) void server.ready.then(() => accept(server, url));
		}
		stubTransport(function StubWebTransport() {
			if (transport === "websocket") throw new Error("UDP blocked");
			const pair = createMockTransportPair(Lite.ALPN_06);
			dial(pair.server);
			return pair.client;
		});
		const globals = globalThis as { WebSocketStream?: unknown };
		const original = globals.WebSocketStream;
		globals.WebSocketStream = linkedWebSocketStream((socket, protocol) => {
			dial(Qmux.accept(socket, { protocol }) as unknown as WebTransport);
		});
		const reload = new Reload({ url, versions: [Lite.ALPN_06], backoff: refusalBackoff });
		try {
			await elapse(clock, () => reload.established.peek() !== undefined);
			expect(reload.established.peek()?.transport).toBe(transport);
			await clock.advance(Duration.millis(1000));
			defined(servers[0]).close();
			await settle();
			// Dial at 0.5 and 3 s, refuse at 2.5 and 5 s.
			for (const index of [1, 2]) {
				await clock.advance(Duration.millis(500));
				expect(servers).toHaveLength(index + 1);
				await clock.advance(Duration.millis(2000));
				expect(reload.established.peek()).toBeUndefined();
				defined(servers[index]).close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
				await settle();
			}
			expect(reload.error.peek()).toBeDefined();
			await clock.advance(Duration.millis(500));
			expect(servers).toHaveLength(3);
		} finally {
			reload.close();
			globals.WebSocketStream = original;
		}
	});
}

for (const version of [Lite.ALPN_06, Lite.ALPN_04] as const) {
	test(`retry window: a healthy ${version} replacement starts a fresh window`, async () => {
		using clock = manual();
		spyOn(Math, "random").mockReturnValue(1);
		spyOn(console, "warn").mockImplementation(() => {});
		const url = new URL("https://relay.example/room");
		const servers: MockTransport[] = [];
		stubTransport(function StubWebTransport() {
			const pair = createMockTransportPair(version);
			servers.push(pair.server);
			void accept(pair.server, url);
			return pair.client;
		});
		const reload = new Reload({ url, versions: [version], websocket: { enabled: false }, backoff: refusalBackoff });
		try {
			for (const index of [0, 1]) {
				await settle();
				// The replacement outlives the deadline started by the first drop.
				await clock.advance(Duration.millis(index === 0 ? 1000 : 5000));
				expect(reload.status.peek()).toBe("connected");
				defined(servers[index]).close();
				await settle();
				await clock.advance(Duration.millis(500));
				expect(servers).toHaveLength(index + 2);
			}
		} finally {
			reload.close();
		}
	});
}

test("retry window: a GOAWAY before SETUP establishes the URL and migrates immediately", async () => {
	using clock = manual();
	spyOn(Math, "random").mockReturnValue(1);
	spyOn(console, "warn").mockImplementation(() => {});
	const servers: MockTransport[] = [];
	stubTransport(function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(pair.server);
		return pair.client;
	});
	const reload = new Reload({
		url: new URL("https://relay.example/room"),
		websocket: { enabled: false },
		backoff: refusalBackoff,
	});
	try {
		await settle();
		await clock.advance(Duration.millis(5000));
		const stream = await Stream.open(defined(servers[0]), { version: Lite.Version.DRAFT_06 });
		await stream.writer.u53(Lite.StreamId.Goaway);
		await new Lite.Goaway("").encode(stream.writer, Lite.Version.DRAFT_06);
		await settle();
		expect(servers).toHaveLength(2);
		// The replacement fails after the old deadline. Only the drain earned a retry.
		defined(servers[1]).close();
		await settle();
		await clock.advance(Duration.millis(500));
		expect(servers).toHaveLength(3);
	} finally {
		reload.close();
	}
});

// A healthy session ends at 0, then every attempt hangs until its 30 ms connect timeout. The
// window counts from the end of that session, as moq-tokio's does, and no attempt starts once
// it has passed.
const windows: [string, Backoff, number, number][] = [
	// Dials at 10, 50, and 90; the last runs past the window and gives up when it fails.
	[
		"an attempt under way finishes past the window",
		{ initial: Duration.millis(10), timeout: Duration.millis(100) },
		120,
		3,
	],
	// The first failure at 50 ms leaves 10 ms, less than the 20 ms wait, so it gives up at the deadline.
	[
		"a wait that reaches the deadline gives up there",
		{ initial: Duration.millis(20), timeout: Duration.millis(60) },
		60,
		1,
	],
	// Zero is a real bound, not "unlimited": the session's end gives up without a redial.
	["a zero window gives up when the session ends", { initial: Duration.millis(10), timeout: Duration.ZERO }, 0, 0],
];
for (const [name, backoff, gaveUp, hung] of windows) {
	test(`retry window: ${name}`, async () => {
		using clock = manual();
		// Full delay every time, so the waits are exact.
		spyOn(Math, "random").mockReturnValue(1);
		spyOn(console, "warn").mockImplementation(() => {});
		const url = new URL("https://relay.example/room");
		const plan = dialPlan((dial) => (dial === 0 ? "ok" : "hang"));
		const reload = new Reload({
			url,
			websocket: { enabled: false },
			timeout: Duration.millis(30),
			backoff: { multiplier: 1, max: Duration.millis(1000), ...backoff },
		});
		try {
			await outlive(clock, reload, plan);
			expect(await elapse(clock, () => reload.error.peek() !== undefined)).toBe(gaveUp);
			// The last failure: a hung attempt's timeout, or the session's own end.
			expect(reload.error.peek() instanceof ConnectTimeout).toBe(hung > 0);
			expect(plan.dials() - 1).toBe(hung);
			expect(plan.hungCloses()).toBe(hung);
		} finally {
			reload.close();
			plan.restore();
		}
	});
}

// The window is checked again when the backoff ends: a timer that fires late, as after the
// device slept, gives up instead of dialing past the window.
test("retry window: a backoff that fires past the window gives up", async () => {
	using clock = manual();
	spyOn(Math, "random").mockReturnValue(1);
	spyOn(console, "warn").mockImplementation(() => {});
	const url = new URL("https://relay.example/room");
	const plan = dialPlan((dial) => (dial === 0 ? "ok" : "hang"));
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		timeout: Duration.millis(30),
		backoff: {
			initial: Duration.millis(10),
			multiplier: 1,
			max: Duration.millis(1000),
			timeout: Duration.millis(100),
		},
	});
	try {
		// A healthy session ends at 0; the window closes at 100 ms.
		await outlive(clock, reload, plan);
		// The redial at 10 ms times out at 40 ms and schedules the next dial for 50 ms.
		await clock.advance(Duration.millis(40));
		for (let i = 0; i < 3; i++) await settle();
		expect(plan.dials()).toBe(2);
		expect(reload.error.peek()).toBeUndefined();
		clock.jump(Duration.millis(200));
		for (let i = 0; i < 3; i++) await settle();
		expect(reload.error.peek()).toBeInstanceOf(ConnectTimeout);
		expect(plan.dials()).toBe(2);
	} finally {
		reload.close();
		plan.restore();
	}
});

// The first session lives past the default healthy bar so the URL retries at all; each later one
// lives 100 ms, so the backoff between them shows how `healthy` scores its end and how `max` caps
// the delay, matching moq-tokio's `connect.backoff`.
const backoffs: [string, Backoff, number[]][] = [
	// Past `initial` but short of the default bar, so each end is a failed attempt.
	["a session short of the default healthy bar escalates", {}, [10, 20, 40]],
	[
		"the defaults double from 200ms to the 5s cap",
		{ initial: undefined, multiplier: undefined, max: undefined },
		[200, 400, 800, 1600, 3200, 5000],
	],
	["a session past the healthy bar resets", { healthy: Duration.millis(50) }, [10, 10, 10]],
	[
		"a null max leaves the delay uncapped",
		{ initial: Duration.millis(1000), multiplier: 4, max: null },
		[1000, 4000, 16000],
	],
	["a max below initial caps the first delay too", { max: Duration.millis(5) }, [5, 5, 5]],
	// Zero is a real cap, not "uncapped".
	["a zero max retries at once", { max: Duration.ZERO }, [0, 0, 0]],
	["a zero multiplier keeps the delay constant", { multiplier: 0 }, [10, 10, 10]],
	["a fractional multiplier below 1 keeps the delay constant", { multiplier: 0.5 }, [10, 10, 10]],
];
for (const [name, backoff, gaps] of backoffs) {
	test(`backoff: ${name}`, async () => {
		using clock = manual();
		// Full delay every time, so the waits are exact.
		spyOn(Math, "random").mockReturnValue(1);
		spyOn(console, "warn").mockImplementation(() => {});
		const url = new URL("https://relay.example/room");
		const servers: Promise<{ abort(): void }>[] = [];
		stubTransport(function StubWebTransport() {
			const pair = createMockTransportPair(Lite.ALPN_06);
			servers.push(accept(pair.server, url));
			return pair.client;
		});
		const reload = new Reload({
			url,
			websocket: { enabled: false },
			backoff: { initial: Duration.millis(10), multiplier: 2, max: Duration.millis(1000), ...backoff },
		});
		try {
			const waited: number[] = [];
			for (let session = 0; session < gaps.length; session++) {
				await waitUntil(() => reload.status.peek() === "connected");
				await clock.advance(Duration.millis(session === 0 ? 1000 : 100));
				(await servers[session])?.abort();
				waited.push(await elapse(clock, () => servers.length === session + 2));
			}
			expect(waited).toEqual([...gaps]);
		} finally {
			reload.close();
		}
	});
}

// The delay after the second failure, 1e601 ms, overflows; it saturates, as Rust's Duration
// does, rather than failing the loop. The 1e301 ms wait itself is never fired: at that
// instant a 100 ms poll no longer advances the clock.
test("backoff: an uncapped delay saturates instead of overflowing", async () => {
	using clock = manual();
	spyOn(console, "warn").mockImplementation(() => {});
	const failed = spyOn(console, "error");
	const url = new URL("https://relay.example/room");
	const servers: Promise<{ abort(): void }>[] = [];
	stubTransport(function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});
	const reload = new Reload({
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(10), multiplier: 1e300, max: null },
	});
	try {
		for (let session = 0; session < 2; session++) {
			await waitUntil(() => reload.status.peek() === "connected");
			if (session === 0) await clock.advance(Duration.millis(1000));
			(await servers[session])?.abort();
			if (session === 0) await elapse(clock, () => servers.length === 2);
		}
		await waitUntil(() => reload.status.peek() === "disconnected");
		for (let i = 0; i < 10; i++) await settle();
		expect(failed).not.toHaveBeenCalled();
		expect(reload.error.peek()).toBeUndefined();
	} finally {
		reload.close();
	}
});

test("a backoff field with no meaning is refused when the loop is built", () => {
	const invalid: Backoff[] = [
		// Zero would count every session as healthy.
		{ healthy: Duration.ZERO },
		{ multiplier: Number.NaN },
		{ multiplier: Number.POSITIVE_INFINITY },
	];
	for (const backoff of invalid) {
		expect(
			() => new Reload({ url: new URL("https://example.com/"), backoff }),
			String(Object.keys(backoff)),
		).toThrow(RangeError);
	}
});

/**
 * An in-memory `WebSocketStream`, which qmux prefers when the platform has one, whose server
 * side `onServer` takes once the client's handshake is offered. The server picks the first
 * subprotocol the client offers.
 */
function linkedWebSocketStream(onServer: (socket: WebSocketStreamLike, protocol: string) => void) {
	return function StubWebSocketStream(url: string, options?: { protocols?: string[] }) {
		const protocol = options?.protocols?.[0] ?? "";
		const up = new TransformStream<Uint8Array | string, Uint8Array | string>();
		const down = new TransformStream<Uint8Array | string, Uint8Array | string>();
		const closed = Promise.withResolvers<{ closeCode: number; reason: string }>();
		const close = () => {
			closed.resolve({ closeCode: 1000, reason: "" });
			up.writable.abort().catch(() => {});
			down.writable.abort().catch(() => {});
		};
		onServer(
			{
				url,
				opened: Promise.resolve({ readable: up.readable, writable: down.writable, protocol, extensions: "" }),
				closed: closed.promise,
				close,
			},
			protocol,
		);
		return {
			url,
			opened: Promise.resolve({ readable: down.readable, writable: up.writable, protocol, extensions: "" }),
			closed: closed.promise,
			close,
		};
	};
}

// A link that fell back to WebSocket while WebTransport was unreachable probes it on a backoff
// and, once it answers, leaves the fallback make-before-break: the old session tells its peer it
// is moving with a GOAWAY and drains while the replacement finishes its handshake over the
// probe's WebTransport session, with no second race, and the status never reports a disconnect.
test("a WebSocket fallback returns to WebTransport once it is reachable", async () => {
	using clock = manual();
	const originalWebTransport = globalThis.WebTransport;
	const originalStream = (globalThis as { WebSocketStream?: unknown }).WebSocketStream;
	const url = new URL("https://fallback-returns.example.com/");

	let blocked = true;
	let probes = 0;
	const sessions: { transport: string; server: Promise<Session> }[] = [];
	globalThis.WebTransport = function StubWebTransport(dialed: string | URL) {
		if (blocked) {
			const refused = Promise.reject(new Error("UDP blocked"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		const pair = createMockTransportPair(Lite.ALPN_06);
		const server = accept(pair.server, new URL(dialed));
		server.catch(() => {});
		sessions.push({ transport: "webtransport", server });
		probes++;
		return pair.client;
	} as unknown as typeof WebTransport;
	(globalThis as { WebSocketStream?: unknown }).WebSocketStream = linkedWebSocketStream((socket, protocol) => {
		const transport = Qmux.accept(socket, { protocol }) as unknown as WebTransport;
		// The negotiated protocol is known once the socket opens.
		sessions.push({ transport: "websocket", server: transport.ready.then(() => accept(transport, url)) });
	});

	const statuses: string[] = [];
	const reload = new Reload({ url, versions: [Lite.ALPN_06], backoff: { initial: Duration.ZERO } });
	const watch = new Effect();
	watch.watch(reload.status, (status) => statuses.push(status));
	try {
		// The fallback joins the race after WebTransport's head start.
		for (let i = 0; i < 10 && reload.established.peek()?.transport !== "websocket"; i++) {
			await clock.advance(Duration.millis(100));
		}
		expect(reload.established.peek()?.transport).toBe("websocket");
		expect(await reload.established.peek()?.stats()).toMatchObject({
			creditStalls: 0,
			creditStalled: Duration.ZERO,
		});
		const fallback = sessions[0];
		if (!fallback) throw new Error("no fallback session");

		// Every probe fails while WebTransport is unreachable; the fallback keeps serving.
		await clock.advance(Duration.millis(70_000));
		expect(reload.established.peek()?.transport).toBe("websocket");

		blocked = false;
		// Past the fourth probe's longest wait after the third.
		for (let i = 0; i < 80 && reload.established.peek()?.transport !== "webtransport"; i++) {
			await clock.advance(Duration.millis(1_000));
		}
		expect(reload.established.peek()?.transport).toBe("webtransport");
		// The probe's session carries the replacement: one WebTransport dial, never another race.
		expect(probes).toBe(1);
		expect(sessions.filter((session) => session.transport === "websocket")).toHaveLength(1);
		expect(await (await fallback.server).draining).toEqual({ uri: "" });
		expect(statuses).not.toContain("disconnected");
	} finally {
		watch.close();
		reload.close();
		for (const session of sessions) (await session.server.catch(() => undefined))?.abort();
		globalThis.WebTransport = originalWebTransport;
		(globalThis as { WebSocketStream?: unknown }).WebSocketStream = originalStream;
	}
});

// A redirect the fallback's peer sends while it drains, after a probe got through but its
// handshake failed, still decides where the replacement goes: the redial after the backoff goes
// where the peer named, not back to the node that is leaving.
test("a redirect from the draining WebSocket fallback is followed", async () => {
	using clock = manual();
	const originalWebTransport = globalThis.WebTransport;
	const originalStream = (globalThis as { WebSocketStream?: unknown }).WebSocketStream;
	const url = new URL("https://fallback-redirect.example.com/");
	const elsewhere = new URL("https://fallback-redirect.example.com:4444/");

	let blocked = true;
	const dialed: string[] = [];
	const servers: Promise<Session>[] = [];
	let fallback: WebTransport | undefined;
	globalThis.WebTransport = function StubWebTransport(to: string | URL) {
		if (blocked) {
			const refused = Promise.reject(new Error("UDP blocked"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		dialed.push(String(to));
		// The leaving node answers the probe, but no MoQ version is in common with it.
		if (new URL(to).port !== elsewhere.port) return createMockTransportPair("h3").client;
		const pair = createMockTransportPair(Lite.ALPN_06);
		const server = accept(pair.server, new URL(to));
		server.catch(() => {});
		servers.push(server);
		return pair.client;
	} as unknown as typeof WebTransport;
	(globalThis as { WebSocketStream?: unknown }).WebSocketStream = linkedWebSocketStream((socket, protocol) => {
		const transport = Qmux.accept(socket, { protocol }) as unknown as WebTransport;
		fallback = transport;
		servers.push(transport.ready.then(() => accept(transport, url)));
	});

	spyOn(console, "warn").mockImplementation(() => {});
	const reload = new Reload({ url, versions: [Lite.ALPN_06], backoff: { initial: Duration.millis(5_000) } });
	try {
		for (let i = 0; i < 10 && reload.established.peek()?.transport !== "websocket"; i++) {
			await clock.advance(Duration.millis(100));
		}
		const server = servers[0];
		if (!server || !fallback) throw new Error("no fallback session");

		blocked = false;
		// The probe gets through, the fallback tells its peer it is leaving, and the handshake
		// over the probe fails, so the loop backs off with the fallback still serving.
		for (let i = 0; i < 20 && dialed.length === 0; i++) await clock.advance(Duration.millis(1_000));
		expect(await (await server).draining).toEqual({ uri: "" });
		await clock.advance(Duration.millis(10));
		expect(reload.established.peek()?.transport).toBe("websocket");

		const stream = await Stream.open(fallback, { version: Lite.Version.DRAFT_06 });
		await stream.writer.u53(Lite.StreamId.Goaway);
		await new Lite.Goaway(elsewhere.href).encode(stream.writer, Lite.Version.DRAFT_06);
		for (let i = 0; i < 100 && reload.established.peek()?.transport !== "webtransport"; i++) {
			await clock.advance(Duration.millis(100));
		}
		expect(reload.established.peek()?.transport).toBe("webtransport");
		expect(dialed.map((to) => new URL(to).port)).toEqual(["", elsewhere.port]);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
		globalThis.WebTransport = originalWebTransport;
		(globalThis as { WebSocketStream?: unknown }).WebSocketStream = originalStream;
	}
});

// A redirect the draining fallback's peer sends while the probe's replacement serves is kept:
// once that replacement closes and the fallback serves again, the redial goes where the peer
// named.
test("a redirect from the draining WebSocket fallback outlives a replacement that closes", async () => {
	using clock = manual();
	const originalWebTransport = globalThis.WebTransport;
	const originalStream = (globalThis as { WebSocketStream?: unknown }).WebSocketStream;
	const url = new URL("https://fallback-held.example.com/");
	const elsewhere = new URL("https://fallback-held.example.com:4444/");

	let blocked = true;
	const dialed: string[] = [];
	const replacements: Promise<Session>[] = [];
	const servers: Promise<Session>[] = [];
	let fallback: WebTransport | undefined;
	// What the fallback serves, which a subscription holds open so it drains rather than closing idle.
	const served = new OriginProducer();
	globalThis.WebTransport = function StubWebTransport(to: string | URL) {
		if (blocked) {
			const refused = Promise.reject(new Error("UDP blocked"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		dialed.push(String(to));
		const pair = createMockTransportPair(Lite.ALPN_06);
		const server = accept(pair.server, new URL(to));
		server.catch(() => {});
		servers.push(server);
		replacements.push(server);
		return pair.client;
	} as unknown as typeof WebTransport;
	(globalThis as { WebSocketStream?: unknown }).WebSocketStream = linkedWebSocketStream((socket, protocol) => {
		const transport = Qmux.accept(socket, { protocol }) as unknown as WebTransport;
		fallback = transport;
		servers.push(transport.ready.then(() => accept(transport, url, { publish: served.consume() })));
	});

	spyOn(console, "warn").mockImplementation(() => {});
	const reload = new Reload({
		url,
		versions: [Lite.ALPN_06],
		backoff: { initial: Duration.millis(1_000) },
		goaway: { handover: Duration.millis(60_000) },
	});
	try {
		for (let i = 0; i < 10 && reload.established.peek()?.transport !== "websocket"; i++) {
			await clock.advance(Duration.millis(100));
		}
		if (!fallback) throw new Error("no fallback session");
		busy(reload.established.peek(), served);

		blocked = false;
		for (let i = 0; i < 20 && reload.established.peek()?.transport !== "webtransport"; i++) {
			await clock.advance(Duration.millis(1_000));
		}
		expect(reload.established.peek()?.transport).toBe("webtransport");

		const stream = await Stream.open(fallback, { version: Lite.Version.DRAFT_06 });
		await stream.writer.u53(Lite.StreamId.Goaway);
		await new Lite.Goaway(elsewhere.href).encode(stream.writer, Lite.Version.DRAFT_06);
		await clock.advance(Duration.millis(10));

		// The replacement closes, so the fallback serves again until the redial.
		(await replacements[0])?.abort();
		for (let i = 0; i < 100 && dialed.length < 2; i++) await clock.advance(Duration.millis(100));
		expect(dialed.map((to) => new URL(to).port)).toEqual(["", elsewhere.port]);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
		globalThis.WebTransport = originalWebTransport;
		(globalThis as { WebSocketStream?: unknown }).WebSocketStream = originalStream;
	}
});

// https://github.com/moq-dev/moq/issues/10372: the replacement's handshake outlasts the whole
// handover window, which starts only once it serves, and neither end's reader loses a frame.
test("leaving the WebSocket fallback keeps subscriptions both ways", async () => {
	using clock = manual();
	const originalStream = (globalThis as { WebSocketStream?: unknown }).WebSocketStream;
	spyOn(console, "warn").mockImplementation(() => {});
	const url = new URL("https://fallback-readers.example.com/");
	const handover = Duration.millis(2_000);

	// The relay's origins, which every session it accepts shares, and the page's.
	const down = new OriginProducer();
	const up = new OriginProducer();
	const page = { publish: new OriginProducer(), consume: new OriginProducer() };
	const tracks = [down, page.publish].map((origin) =>
		defined(publish(origin, Path.from("cam")).createTrack("video") ?? undefined),
	);
	let blocked = true;
	const held = Promise.withResolvers<void>();
	const transports: WebTransport[] = [];
	const serve = (transport: WebTransport) => {
		transports.push(transport);
		void accept(transport, url, { publish: down.consume(), consume: up }).catch(() => {});
	};
	stubTransport(function StubWebTransport() {
		if (blocked) {
			const refused = Promise.reject(new Error("UDP blocked"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		const pair = createMockTransportPair(Lite.ALPN_07);
		// QUIC reaches the relay at once, but the MoQ handshake over it is slow.
		void held.promise.then(() => serve(pair.server));
		return pair.client;
	});
	(globalThis as { WebSocketStream?: unknown }).WebSocketStream = linkedWebSocketStream((socket, protocol) => {
		const transport: unknown = Qmux.accept(socket, { protocol });
		void (transport as WebTransport).ready.then(() => serve(transport as WebTransport));
	});

	const reload = new Reload({
		url,
		versions: [Lite.ALPN_07],
		publish: page.publish.consume(),
		consume: page.consume,
		goaway: { handover },
	});
	const watched = [page.consume, up].map((origin) => origin.follow(Path.from("cam")));
	const received: number[][] = [[], []];
	const failed: unknown[] = [];
	let sent = 0;
	const write = async () => {
		for (const track of tracks) {
			track.writeFrame({ payload: new Uint8Array([sent]), timestamp: Timestamp.unscaled(sent) });
		}
		sent++;
		await clock.advance(Duration.millis(100));
	};
	try {
		for (let i = 0; i < 50 && watched.some((follow) => !follow.active.peek()); i++) {
			await clock.advance(Duration.millis(100));
		}
		expect(reload.established.peek()?.transport).toBe("websocket");
		watched.forEach((follow, i) => {
			const reader = defined(follow.active.peek()).track("video").subscribe().ordered();
			void (async () => {
				for (let frame = await reader.readFrame(); frame; frame = await reader.readFrame()) {
					received[i]?.push(Number(frame.group));
				}
			})().catch((err: unknown) => failed.push(err));
		});
		await clock.advance(Duration.millis(100));
		await write();

		const fallback = reload.established.peek();
		blocked = false;
		// Long past the probe and then the whole handover window, all on the fallback.
		for (let i = 0; i < 150; i++) await write();
		expect(reload.established.peek()).toBe(fallback);
		held.resolve();
		for (let i = 0; i < 50 && reload.established.peek() === fallback; i++) await write();
		expect(reload.established.peek()?.transport).toBe("webtransport");
		for (let i = 0; i < 30; i++) await write();
		expect(transports).toHaveLength(2);

		expect(failed).toEqual([]);
		const all = Array.from({ length: sent }, (_, i) => i);
		expect(received).toEqual([all, all]);
	} finally {
		reload.close();
		for (const follow of watched) follow.close();
		for (const transport of transports) transport.close();
		(globalThis as { WebSocketStream?: unknown }).WebSocketStream = originalStream;
	}
});

// Leaving a fallback for the probe would end the session before it, which its readers still use.
test("a fallback session is not left while its predecessor drains", async () => {
	using clock = manual();
	const originalStream = (globalThis as { WebSocketStream?: unknown }).WebSocketStream;
	spyOn(console, "warn").mockImplementation(() => {});
	const url = new URL("https://fallback-drains.example.com/");
	const served = new OriginProducer();
	const sockets: WebTransport[] = [];
	let blocked = true;
	stubTransport(function StubWebTransport() {
		if (blocked) {
			const refused = Promise.reject(new Error("UDP blocked"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		const pair = createMockTransportPair(Lite.ALPN_07);
		void accept(pair.server, url).catch(() => {});
		return pair.client;
	});
	(globalThis as { WebSocketStream?: unknown }).WebSocketStream = linkedWebSocketStream((socket, protocol) => {
		const accepted: unknown = Qmux.accept(socket, { protocol });
		const transport = accepted as WebTransport;
		// Only the first session serves the reader, so it has nowhere to move.
		const publish = sockets.push(transport) === 1 ? served : new OriginProducer();
		void transport.ready.then(() => accept(transport, url, { publish: publish.consume() })).catch(() => {});
	});
	const reload = new Reload({ url, versions: [Lite.ALPN_07], goaway: { handover: Duration.millis(60_000) } });
	try {
		for (let i = 0; i < 50 && !reload.established.peek(); i++) await clock.advance(Duration.millis(100));
		const first = defined(reload.established.peek());
		busy(first, served);
		await clock.advance(Duration.millis(2_000));
		const stream = await Stream.open(defined(sockets[0]), { version: Lite.Version.DRAFT_07 });
		await stream.writer.u53(Lite.StreamId.Goaway);
		await new Lite.Goaway("").encode(stream.writer, Lite.Version.DRAFT_07);
		for (let i = 0; i < 50 && reload.established.peek() === first; i++) await clock.advance(Duration.millis(100));
		expect(reload.established.peek()?.transport).toBe("websocket");

		blocked = false;
		for (let i = 0; i < 50; i++) await clock.advance(Duration.millis(1_000));
		expect(first.closed.peek()).toBeUndefined();
		expect(reload.established.peek()?.transport).toBe("websocket");
		for (let i = 0; i < 20; i++) await clock.advance(Duration.millis(1_000));
		expect(first.closed.peek()).not.toBeUndefined();
		expect(reload.established.peek()?.transport).toBe("webtransport");
	} finally {
		reload.close();
		for (const transport of sockets) transport.close();
		(globalThis as { WebSocketStream?: unknown }).WebSocketStream = originalStream;
	}
});

test("a WebSocket win survives the session ending for an immediate redial", async () => {
	using clock = manual();
	const originalWebTransport = globalThis.WebTransport;
	const originalStream = (globalThis as { WebSocketStream?: unknown }).WebSocketStream;
	const url = new URL("https://fallback-ends.example.com/");

	const dials: Instant[] = [];
	const servers: Promise<Session>[] = [];
	globalThis.WebTransport = function BlockedWebTransport() {
		const refused = Promise.reject(new Error("UDP blocked"));
		refused.catch(() => {});
		return { ready: refused, closed: refused, close() {} };
	} as unknown as typeof WebTransport;
	(globalThis as { WebSocketStream?: unknown }).WebSocketStream = linkedWebSocketStream((socket, protocol) => {
		dials.push(now());
		const transport = Qmux.accept(socket, { protocol }) as unknown as WebTransport;
		servers.push(transport.ready.then(() => accept(transport, url)));
	});

	const reload = new Reload({ url, versions: [Lite.ALPN_06], backoff: { initial: Duration.ZERO } });
	try {
		for (let i = 0; i < 10 && reload.established.peek()?.transport !== "websocket"; i++) {
			await clock.advance(Duration.millis(100));
		}
		const first = servers[0];
		if (!first) throw new Error("no fallback session");
		// Let the server's half of the handshake finish, and the session become healthy, before ending it.
		await clock.advance(Duration.millis(1000));
		(await first).abort();
		const ended = now();
		for (let i = 0; i < 20 && dials.length < 2; i++) {
			await clock.advance(Duration.millis(100));
		}
		const redial = dials[1];
		if (redial === undefined) throw new Error("never redialed the fallback");
		expect(redial.since(ended)).toEqual(Duration.ZERO);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
		globalThis.WebTransport = originalWebTransport;
		(globalThis as { WebSocketStream?: unknown }).WebSocketStream = originalStream;
	}
});

test("freeze suspends until visible and preserves established state across resume", async () => {
	const { doc } = stubPage();
	using clock = manual();
	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	const servers: Promise<Session>[] = [];
	const closed: boolean[] = [];

	stubTransport(function StubWebTransport() {
		const index = dials.peek();
		dials.update((n) => n + 1);
		// Fail the first redial after resume to prove #establishedHref survived suspend.
		if (index === 1) {
			const refused = Promise.reject(new Error("transient radio wakeup failure"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		const pair = createMockTransportPair(Lite.ALPN_06);
		const pos = closed.length;
		closed.push(false);
		void pair.client.closed.then(() => {
			closed[pos] = true;
		});
		servers.push(accept(pair.server, url));
		return pair.client;
	});
	spyOn(console, "warn").mockImplementation(() => {});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(100), multiplier: 1, max: Duration.millis(100), timeout: null },
	});
	try {
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		expect(dials.peek()).toBe(1);

		// Freezing a hidden tab aborts the active session and stays suspended.
		doc.hidden = true;
		doc.dispatchEvent(new Event("freeze"));
		await clock.drive(waitFor(reload.established, (session) => session === undefined));
		await waitUntil(() => closed[0] === true);
		expect(reload.status.peek()).toBe("disconnected");

		// Page Lifecycle `resume` transitions frozen -> hidden (`doc.hidden === true`), so it
		// must not redial while the tab is still in the background.
		doc.dispatchEvent(new Event("resume"));
		await clock.advance(Duration.millis(500));
		expect(dials.peek()).toBe(1);
		expect(reload.status.peek()).toBe("disconnected");

		// Becoming visible resumes dialing; the transient failure retries instead of giving up.
		doc.hidden = false;
		doc.dispatchEvent(new Event("visibilitychange"));
		await clock.drive(waitFor(dials, (n) => n >= 2));
		await clock.advance(Duration.millis(200));
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		expect(dials.peek()).toBe(3);
		expect(reload.error.peek()).toBeUndefined();
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});

test("resume when already visible reconnects immediately", async () => {
	const { doc } = stubPage();
	using clock = manual();
	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	const servers: Promise<Session>[] = [];

	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(1000), multiplier: 1, max: Duration.millis(1000), timeout: null },
	});
	try {
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		expect(dials.peek()).toBe(1);

		doc.dispatchEvent(new Event("freeze"));
		await clock.drive(waitFor(reload.established, (session) => session === undefined));

		// `doc.hidden` is false, so `resume` clears suspension without waiting for `visibilitychange`.
		doc.dispatchEvent(new Event("resume"));
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		expect(dials.peek()).toBe(2);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});

test("online wakes a connection waiting in backoff and resets the escalated delay", async () => {
	const { win } = stubPage();
	using clock = manual();
	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	const servers: Promise<Session>[] = [];
	let fail = false;

	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		if (fail) {
			const refused = Promise.reject(new Error("offline"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});
	spyOn(console, "warn").mockImplementation(() => {});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: {
			initial: Duration.millis(1000),
			multiplier: 4,
			max: Duration.millis(16_000),
			healthy: Duration.millis(1000),
			timeout: null,
		},
	});
	try {
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		await clock.advance(Duration.millis(1000));

		// Drop the healthy session and fail twice so the backoff escalates to 16s (wait >= 4s).
		fail = true;
		(await servers[0])?.abort();
		await clock.drive(waitFor(reload.established, (session) => session === undefined));
		// Advance past the 1s and 4s backoffs so dial 2 and dial 3 both fail.
		await clock.advance(Duration.millis(1000));
		await clock.drive(waitFor(dials, (n) => n >= 2));
		await clock.advance(Duration.millis(4000));
		await clock.drive(waitFor(dials, (n) => n >= 3));
		await settle();
		expect(dials.peek()).toBe(3);

		// Still waiting in the 4-16s backoff after 10ms.
		await clock.advance(Duration.millis(10));
		expect(dials.peek()).toBe(3);

		// `online` wakes the backoff immediately without waiting out 4-16s.
		win.dispatchEvent(new Event("online"));
		await clock.drive(waitFor(dials, (n) => n >= 4));
		await settle();

		// Dial 4 also failed, but `online` reset the escalated delay back to `initial` (<= 1000ms),
		// so dial 5 starts within 1000ms rather than 4-16s.
		fail = false;
		await clock.advance(Duration.millis(1000));
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		expect(dials.peek()).toBe(5);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});

test("online does not disturb a live session, suspended loop, or expired retry window", async () => {
	const { win, doc } = stubPage();
	using clock = manual();
	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	const servers: Promise<Session>[] = [];
	let fail = false;

	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		if (fail) {
			const refused = Promise.reject(new Error("offline"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});
	spyOn(console, "warn").mockImplementation(() => {});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: {
			initial: Duration.millis(20_000),
			multiplier: 2,
			max: Duration.millis(20_000),
			healthy: Duration.millis(1000),
			timeout: Duration.millis(6000),
		},
	});
	try {
		const first = await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		await clock.advance(Duration.millis(1000));

		// Online while connected leaves the live session untouched.
		win.dispatchEvent(new Event("online"));
		await settle();
		expect(dials.peek()).toBe(1);
		expect(reload.established.peek()).toBe(first);

		// Online while suspended does not redial.
		doc.hidden = true;
		doc.dispatchEvent(new Event("freeze"));
		await clock.drive(waitFor(reload.established, (session) => session === undefined));
		win.dispatchEvent(new Event("online"));
		await clock.advance(Duration.millis(100));
		expect(dials.peek()).toBe(1);

		// Resume and reconnect, then drop so the 6s timeout window starts.
		doc.hidden = false;
		doc.dispatchEvent(new Event("visibilitychange"));
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		await clock.advance(Duration.millis(1000));
		expect(dials.peek()).toBe(2);

		fail = true;
		(await servers[1])?.abort();
		await clock.drive(waitFor(reload.established, (session) => session === undefined));

		// Online before the 6s deadline wakes and dials even if the backoff wait reached the deadline.
		await clock.advance(Duration.millis(1000));
		win.dispatchEvent(new Event("online"));
		await clock.drive(waitFor(dials, (n) => n >= 3));

		// Advancing past the 6s deadline gives up; a subsequent `online` does not redial.
		await clock.advance(Duration.millis(6000));
		await clock.drive(waitFor(reload.error, (error) => error !== undefined));
		const afterGiveUp = dials.peek();
		win.dispatchEvent(new Event("online"));
		await clock.advance(Duration.millis(1000));
		expect(dials.peek()).toBe(afterGiveUp);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});

test("visibilitychange wakes a pending backoff without disturbing a live session", async () => {
	const { doc } = stubPage();
	using clock = manual();
	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	const servers: Promise<Session>[] = [];

	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});
	spyOn(console, "warn").mockImplementation(() => {});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: {
			initial: Duration.millis(10_000),
			multiplier: 1,
			max: Duration.millis(10_000),
			healthy: Duration.millis(1000),
			timeout: null,
		},
	});
	try {
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		await clock.advance(Duration.millis(1000));

		// Drop while backgrounded (not frozen): enters a 5-10s backoff.
		doc.hidden = true;
		doc.dispatchEvent(new Event("visibilitychange"));
		(await servers[0])?.abort();
		await clock.drive(waitFor(reload.established, (session) => session === undefined));
		await clock.advance(Duration.millis(10));
		expect(dials.peek()).toBe(1);

		// Returning to visible wakes the pending retry promptly.
		doc.hidden = false;
		doc.dispatchEvent(new Event("visibilitychange"));
		const second = await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		expect(dials.peek()).toBe(2);

		// Another visibilitychange while connected does not disturb the live session.
		doc.dispatchEvent(new Event("visibilitychange"));
		await settle();
		expect(dials.peek()).toBe(2);
		expect(reload.established.peek()).toBe(second);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});

test("close removes all browser lifecycle and online listeners", () => {
	const { win, doc } = stubPage();
	const registered: { target: string; type: string; signal: AbortSignal | undefined }[] = [];
	const record = (name: string, target: EventTarget) => {
		const add = target.addEventListener.bind(target);
		target.addEventListener = ((
			type: string,
			listener: EventListenerOrEventListenerObject,
			options?: boolean | AddEventListenerOptions,
		) => {
			registered.push({
				target: name,
				type,
				signal: typeof options === "object" ? options?.signal : undefined,
			});
			add(type, listener, options);
		}) as typeof target.addEventListener;
	};
	record("window", win);
	record("document", doc);

	const reload = new Reload({ enabled: false });
	const byTarget = (name: string) => registered.filter((r) => r.target === name).map((r) => r.type);
	expect(byTarget("window")).toEqual(expect.arrayContaining(["pagehide", "pageshow", "unload", "online"]));
	expect(byTarget("document")).toEqual(expect.arrayContaining(["freeze", "resume", "visibilitychange"]));
	expect(registered.every((r) => r.signal !== undefined && !r.signal.aborted)).toBe(true);

	reload.close();
	expect(registered.every((r) => r.signal?.aborted === true)).toBe(true);
});

test("visibilitychange preserves an in-flight connection across hide and show", async () => {
	const { doc } = stubPage();
	using clock = manual();
	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	let aborts = 0;
	const servers: Promise<Session>[] = [];

	// Subcase 1: transport is still opening across a brief hide/show.
	const dialReady = Promise.withResolvers<void>();
	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		const pair = createMockTransportPair(Lite.ALPN_06);
		const close = pair.client.close.bind(pair.client);
		pair.client.close = (info?: WebTransportCloseInfo) => {
			aborts++;
			close(info);
		};
		Object.defineProperty(pair.client, "ready", { value: dialReady.promise });
		servers.push(accept(pair.server, url));
		return pair.client;
	});

	const dialing = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(100), multiplier: 1, max: Duration.millis(100), timeout: null },
	});
	try {
		await clock.drive(waitFor(dials, (n) => n === 1));
		await settle();

		doc.hidden = true;
		doc.dispatchEvent(new Event("visibilitychange"));
		await settle();
		doc.hidden = false;
		doc.dispatchEvent(new Event("visibilitychange"));
		await settle();
		expect(aborts).toBe(0);
		expect(dials.peek()).toBe(1);

		dialReady.resolve();
		await clock.drive(waitFor(dialing.established, (session) => session !== undefined));
		expect(aborts).toBe(0);
		expect(dials.peek()).toBe(1);
	} finally {
		dialing.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}

	// Subcase 2: transport has opened and is waiting for auth acceptance across hide/show.
	const authDials = new Signal(0);
	let authAborts = 0;
	const authServers: Promise<Session>[] = [];
	const acceptAuth = Promise.withResolvers<void>();
	stubTransport(function StubWebTransport() {
		authDials.update((n) => n + 1);
		const pair = createMockTransportPair(Lite.ALPN_06);
		const close = pair.client.close.bind(pair.client);
		pair.client.close = (info?: WebTransportCloseInfo) => {
			authAborts++;
			close(info);
		};
		void acceptAuth.promise.then(() => {
			authServers.push(accept(pair.server, url));
		});
		return pair.client;
	});

	const awaitingAuth = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(100), multiplier: 1, max: Duration.millis(100), timeout: null },
	});
	try {
		await clock.drive(waitFor(authDials, (n) => n === 1));
		await settle();
		expect(awaitingAuth.status.peek()).toBe("connecting");
		expect(awaitingAuth.established.peek()).toBeUndefined();

		doc.hidden = true;
		doc.dispatchEvent(new Event("visibilitychange"));
		await settle();
		doc.hidden = false;
		doc.dispatchEvent(new Event("visibilitychange"));
		await settle();
		expect(authAborts).toBe(0);
		expect(authDials.peek()).toBe(1);

		acceptAuth.resolve();
		await clock.drive(waitFor(awaitingAuth.established, (session) => session !== undefined));
		expect(authAborts).toBe(0);
		expect(authDials.peek()).toBe(1);
	} finally {
		awaitingAuth.close();
		for (const server of authServers) (await server.catch(() => undefined))?.abort();
	}
});

test("freeze aborts an in-flight dial and starts fresh on return", async () => {
	const { doc } = stubPage();
	using clock = manual();
	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	let aborts = 0;
	const servers: Promise<Session>[] = [];
	let hang = true;

	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		if (hang) {
			return {
				ready: new Promise<void>(() => {}),
				closed: new Promise<void>(() => {}),
				close() {
					aborts++;
				},
			};
		}
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(100), multiplier: 1, max: Duration.millis(100), timeout: null },
	});
	try {
		await clock.drive(waitFor(dials, (n) => n === 1));
		await settle();

		doc.hidden = true;
		doc.dispatchEvent(new Event("freeze"));
		await settle();
		expect(aborts).toBe(1);

		hang = false;
		doc.hidden = false;
		doc.dispatchEvent(new Event("visibilitychange"));
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		expect(dials.peek()).toBe(2);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});

test("online restarts a hanging in-flight dial within the retry window and respects the deadline", async () => {
	const { win } = stubPage();
	using clock = manual();
	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	let aborts = 0;
	const servers: Promise<Session>[] = [];
	let hang = false;

	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		if (hang) {
			return {
				ready: new Promise<void>(() => {}),
				closed: new Promise<void>(() => {}),
				close() {
					aborts++;
				},
			};
		}
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});
	spyOn(console, "warn").mockImplementation(() => {});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: {
			initial: Duration.millis(100),
			multiplier: 1,
			max: Duration.millis(100),
			healthy: Duration.millis(1000),
			timeout: Duration.millis(5000),
		},
	});
	try {
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		await clock.advance(Duration.millis(1000));

		// Drop the healthy session; attempt 2 hangs on a blackholed socket.
		hang = true;
		(await servers[0])?.abort();
		await clock.drive(waitFor(reload.established, (session) => session === undefined));
		await clock.advance(Duration.millis(200));
		await clock.drive(waitFor(dials, (n) => n === 2));

		// Online before the 5s retry deadline aborts the hanging dial and starts attempt 3.
		await clock.advance(Duration.millis(100));
		win.dispatchEvent(new Event("online"));
		await clock.drive(waitFor(dials, (n) => n === 3));
		expect(aborts).toBe(1);

		// Once past the 5s retry deadline, online does not start another dial.
		await clock.advance(Duration.millis(5000));
		const afterDeadline = dials.peek();
		win.dispatchEvent(new Event("online"));
		await settle();
		expect(dials.peek()).toBe(afterDeadline);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});

for (const mode of ["disabled", "unsupported"]) {
	test(`WebSocket retries cap at 5 s with WebTransport ${mode} while hidden or offline`, async () => {
		using clock = manual();
		const { doc, nav } = stubPage();
		doc.hidden = mode === "disabled";
		nav.onLine = mode !== "unsupported";
		stubTransport(mode === "disabled" ? class {} : undefined);
		spyOn(Math, "random").mockReturnValue(1);
		spyOn(console, "warn").mockImplementation(() => {});

		const url = new URL("https://example.com/");
		const servers: Promise<Session>[] = [];
		const runtime = globalThis as { WebSocketStream?: unknown };
		const original = runtime.WebSocketStream;
		onTestFinished(() => (runtime.WebSocketStream = original));
		runtime.WebSocketStream = linkedWebSocketStream((socket, protocol) => {
			const transport = Qmux.accept(socket, { protocol }) as unknown as WebTransport;
			servers.push(transport.ready.then(() => accept(transport, url)));
		});

		const reload = new Reload({
			url,
			versions: [Lite.ALPN_06],
			webtransport: { enabled: mode !== "disabled" },
			backoff: { initial: Duration.secs(4) },
		});
		try {
			for (const [index, gap] of [4_000, 5_000].entries()) {
				await clock.drive(waitFor(reload.established, Boolean));
				(await servers[index])?.abort();
				expect(await elapse(clock, () => servers.length === index + 2)).toBe(gap);
			}
		} finally {
			reload.close();
			for (const server of servers) (await server.catch(() => undefined))?.abort();
		}
	});
}

const backgroundDelays = [200, 400, 800, 1_600, 3_200, 6_400, 12_800, 25_600, 30_000, 30_000];

test("default backoff caps at 30 s while hidden and clamps back to 5 s when visible", async () => {
	const { doc } = stubPage();
	using clock = manual();
	// Pin jitter to the full delay.
	spyOn(Math, "random").mockReturnValue(1);
	spyOn(console, "warn").mockImplementation(() => {});

	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	const servers: Promise<Session>[] = [];
	let fail = false;

	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		if (fail) {
			const refused = Promise.reject(new Error("offline"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
	});
	try {
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		await clock.advance(Duration.secs(1));
		expect(dials.peek()).toBe(1);

		// Hide the page and drop the healthy session so retries escalate while hidden.
		doc.hidden = true;
		doc.dispatchEvent(new Event("visibilitychange"));
		fail = true;
		(await servers[0])?.abort();
		await clock.drive(waitFor(reload.established, (session) => session === undefined));
		await settle();

		// Hidden retries escalate past the 5 s visible cap.
		for (const [step, expected] of backgroundDelays.entries()) {
			const before = step + 1;
			await clock.advance(Duration.millis(expected - 1));
			expect(dials.peek()).toBe(before);
			await clock.advance(Duration.millis(1));
			await clock.drive(waitFor(dials, (n) => n === before + 1));
			await settle();
		}
		expect(dials.peek()).toBe(11);

		// Returning to visible wakes the pending 30 s wait immediately.
		await clock.advance(Duration.millis(100));
		expect(dials.peek()).toBe(11);
		doc.hidden = false;
		doc.dispatchEvent(new Event("visibilitychange"));
		await clock.drive(waitFor(dials, (n) => n === 12));
		await settle();

		// That foreground dial also failed, but its backoff clamps back to the 5 s visible cap.
		fail = false;
		await clock.advance(Duration.millis(4_999));
		expect(dials.peek()).toBe(12);
		await clock.advance(Duration.millis(1));
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		expect(dials.peek()).toBe(13);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});

test("an explicit backoff.max is respected while hidden or offline", async () => {
	const { doc, nav } = stubPage();
	using clock = manual();
	spyOn(Math, "random").mockReturnValue(1);
	spyOn(console, "warn").mockImplementation(() => {});

	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	const servers: Promise<Session>[] = [];
	let fail = false;

	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		if (fail) {
			const refused = Promise.reject(new Error("offline"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(100), multiplier: 2, max: Duration.millis(200), timeout: null },
	});
	try {
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		await clock.advance(Duration.secs(1));

		doc.hidden = true;
		nav.onLine = false;
		doc.dispatchEvent(new Event("visibilitychange"));
		fail = true;
		(await servers[0])?.abort();
		await clock.drive(waitFor(reload.established, (session) => session === undefined));
		await settle();

		await clock.advance(Duration.millis(100));
		await clock.drive(waitFor(dials, (n) => n === 2));
		await settle();
		await clock.advance(Duration.millis(200));
		await clock.drive(waitFor(dials, (n) => n === 3));
		await settle();
		await clock.advance(Duration.millis(200));
		await clock.drive(waitFor(dials, (n) => n === 4));
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});

test("offline browser keeps retrying at the 30 s background ceiling and wakes on online or visibilitychange", async () => {
	const { win, doc, nav } = stubPage();
	using clock = manual();
	spyOn(Math, "random").mockReturnValue(1);
	spyOn(console, "warn").mockImplementation(() => {});

	const url = new URL("https://example.com/");
	const dials = new Signal(0);
	const servers: Promise<Session>[] = [];
	let fail = false;

	stubTransport(function StubWebTransport() {
		dials.update((n) => n + 1);
		if (fail) {
			const refused = Promise.reject(new Error("offline"));
			refused.catch(() => {});
			return { ready: refused, closed: refused, close() {} };
		}
		const pair = createMockTransportPair(Lite.ALPN_06);
		servers.push(accept(pair.server, url));
		return pair.client;
	});

	const reload = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
	});
	try {
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		await clock.advance(Duration.secs(1));
		expect(dials.peek()).toBe(1);

		// Session drops while navigator.onLine is false: retries continue at the slower 30 s cap.
		nav.onLine = false;
		fail = true;
		(await servers[0])?.abort();
		await clock.drive(waitFor(reload.established, (session) => session === undefined));
		await settle();

		for (const [step, expected] of backgroundDelays.entries()) {
			const before = step + 1;
			await clock.advance(Duration.millis(expected - 1));
			expect(dials.peek()).toBe(before);
			await clock.advance(Duration.millis(1));
			await clock.drive(waitFor(dials, (n) => n === before + 1));
			await settle();
		}
		expect(dials.peek()).toBe(11);

		// Even with a false offline signal, returning to the tab wakes the pending wait immediately.
		await clock.advance(Duration.millis(100));
		expect(dials.peek()).toBe(11);
		doc.hidden = false;
		doc.dispatchEvent(new Event("visibilitychange"));
		await clock.drive(waitFor(dials, (n) => n === 12));
		await settle();

		// Coming back online wakes the wait immediately and resets the delay to `initial` (200 ms).
		await clock.advance(Duration.millis(100));
		expect(dials.peek()).toBe(12);
		nav.onLine = true;
		win.dispatchEvent(new Event("online"));
		await clock.drive(waitFor(dials, (n) => n === 13));
		await settle();

		// The dial failed, but `online` reset the delay to 200 ms and restored the 5 s ceiling.
		fail = false;
		await clock.advance(Duration.millis(199));
		expect(dials.peek()).toBe(13);
		await clock.advance(Duration.millis(1));
		await clock.drive(waitFor(reload.established, (session) => session !== undefined));
		expect(dials.peek()).toBe(14);
	} finally {
		reload.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}

	// With a finite backoff.timeout, offline retries still give up at the deadline.
	nav.onLine = true;
	fail = false;
	const bounded = new Reload({
		enabled: true,
		url,
		websocket: { enabled: false },
		backoff: {
			initial: Duration.secs(1),
			multiplier: 2,
			timeout: Duration.secs(5),
		},
	});
	try {
		await clock.drive(waitFor(bounded.established, (session) => session !== undefined));
		await clock.advance(Duration.secs(1));

		nav.onLine = false;
		fail = true;
		(await servers.at(-1))?.abort();
		await clock.drive(waitFor(bounded.established, (session) => session === undefined));
		await settle();

		await clock.advance(Duration.millis(4_999));
		expect(bounded.error.peek()).toBeUndefined();
		await clock.advance(Duration.millis(1));
		await clock.drive(waitFor(bounded.error, (error) => error !== undefined));

		const afterGiveUp = dials.peek();
		nav.onLine = true;
		win.dispatchEvent(new Event("online"));
		await settle();
		expect(dials.peek()).toBe(afterGiveUp);
	} finally {
		bounded.close();
		for (const server of servers) (await server.catch(() => undefined))?.abort();
	}
});
