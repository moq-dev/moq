// What dials again after a loop stopped: a browser page coming back, `retry()`, or nothing.

import { afterEach, beforeEach, expect, mock, spyOn, test } from "bun:test";
import { Duration, type Installed, sleep } from "@moq/clock";
import { Manual } from "@moq/clock/test";
// Loaded up front: the WebSocket fallback imports it on first use, which a Manual clock cannot wait out.
import "@moq/qmux";
import { Signal } from "@moq/signals";
import { defined } from "../defined.test-util.ts";
import { SessionCode } from "../error.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair, type MockTransport } from "../mock.ts";
import { Stream } from "../stream.ts";
import { accept } from "./accept.ts";
import { Connection, resetShared } from "./pool.ts";

const url = new URL("https://relay.example/room");
const LINGER = 2000;
// Past the head start a dial gives WebTransport over the WebSocket fallback, so a failed one has settled.
const FAILED = 1000;
// Longer than any backoff or retry window here, so a loop left running would have dialed.
const LONG = 120_000;

let clock: Manual;
let installed: Installed;
const originals = new Map<string, PropertyDescriptor | undefined>();
let win: EventTarget;
let doc: EventTarget & { hidden: boolean };

/** How a relay answers the next dials. */
type Relay =
	/** Serves the session. */
	| "up"
	/** Refuses the credential during the handshake. */
	| "refusing"
	/** Closes the session once it is up, before accepting its credential. */
	| "closing"
	/** Fails the transport's handshake. */
	| "unreachable"
	/** Leaves the dial pending. */
	| "silent";
let relay: Relay;
let dials: number;
let servers: MockTransport[];

beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
	win = new EventTarget();
	doc = Object.assign(new EventTarget(), { hidden: false });
	relay = "unreachable";
	dials = 0;
	servers = [];
	const globals = {
		window: win,
		document: doc,
		navigator: { onLine: true },
		WebSocket: undefined,
		WebTransport: function StubWebTransport() {
			dials++;
			if (relay === "unreachable" || relay === "silent") {
				const { promise, reject } = Promise.withResolvers<never>();
				promise.catch(() => {});
				if (relay === "unreachable") reject(new Error("unreachable"));
				return { ready: promise, closed: promise, close: () => reject(new Error("closed")) };
			}
			const pair = createMockTransportPair(Lite.ALPN_06);
			servers.push(pair.server);
			if (relay === "up") void accept({ transport: pair.server, url });
			else if (relay === "closing") void sleep(Duration.millis(10)).then(() => pair.server.close());
			else pair.server.close({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
			return pair.client;
		},
	};
	for (const [name, value] of Object.entries(globals)) {
		originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
		Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
	}
	spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(async () => {
	resetShared();
	// An entry a stopped loop took out of the pool closes on its last handle's linger timer.
	await advance(LINGER);
	mock.restore();
	for (const [name, original] of originals) {
		if (original) Object.defineProperty(globalThis, name, original);
		else Reflect.deleteProperty(globalThis, name);
	}
	installed.close();
});

function advance(ms = 0): Promise<void> {
	return clock.advance(Duration.millis(ms));
}

/** Dispatch `type` and let whatever it started run. */
async function fire(target: EventTarget, type: string): Promise<void> {
	target.dispatchEvent(new Event(type));
	await advance();
}

async function hide(): Promise<void> {
	doc.hidden = true;
	await fire(doc, "visibilitychange");
}

/** Each way a page comes back, from leaving to returned. */
const returns: Record<string, () => Promise<void>> = {
	online: () => fire(win, "online"),
	async visible() {
		await hide();
		doc.hidden = false;
		await fire(doc, "visibilitychange");
	},
	async restored() {
		await hide();
		await fire(win, "pagehide");
		doc.hidden = false;
		await fire(win, "pageshow");
	},
	async thawed() {
		await hide();
		await fire(doc, "freeze");
		// Chrome resumes a frozen tab before it turns visible.
		await fire(doc, "resume");
		doc.hidden = false;
		await fire(doc, "visibilitychange");
	},
	async "thawed visible"() {
		await fire(doc, "freeze");
		await fire(doc, "resume");
	},
};

/** How many dials `act` causes, however long after. */
async function dialed(act: () => void | Promise<void>): Promise<number> {
	const before = dials;
	await act();
	await advance(LONG);
	return dials - before;
}

for (const failure of ["unreachable", "refusing", "closing"] as const) {
	test(`a failed first connection dials once per page return, relay ${failure}`, async () => {
		relay = failure;
		const connection = new Connection({ url, share: false });
		try {
			// Stopped, with no loop behind it.
			expect(await dialed(() => {})).toBe(1);
			expect(connection.status.peek()).toBe("disconnected");

			// Neither the first load's own event nor a page still away is a return.
			expect(await dialed(() => fire(win, "pageshow"))).toBe(0);
			expect(await dialed(hide)).toBe(0);
			expect(await dialed(() => fire(win, "online"))).toBe(0);
			doc.hidden = false;

			for (const [name, comeBack] of Object.entries(returns)) {
				const stopped = connection.error.peek();
				expect(stopped, name).toBeDefined();
				expect(await dialed(comeBack), name).toBe(1);
				// Stopped again, on the new attempt's failure.
				expect(connection.error.peek(), name).toBeDefined();
				expect(connection.error.peek(), name).not.toBe(stopped);
				expect(connection.status.peek(), name).toBe("disconnected");
			}

			relay = "up";
			expect(await dialed(() => fire(win, "online"))).toBe(1);
			expect(connection.status.peek()).toBe("connected");
			expect(connection.error.peek()).toBeUndefined();

			// An online event may confirm an interface handoff even while the session remains live.
			expect(await dialed(defined(returns.online)), "online").toBe(1);
			expect(await dialed(defined(returns.visible)), "visible").toBe(0);
			expect(await dialed(() => connection.retry())).toBe(0);
		} finally {
			connection.close();
		}
	});
}

test("events that arrive together, or while dialing, share one attempt", async () => {
	const connection = new Connection({ url, share: false, timeout: null });
	try {
		await advance(FAILED);
		expect(connection.error.peek()).toBeDefined();
		relay = "silent";
		dials = 0;
		// In one turn, before the first could start its dial.
		doc.dispatchEvent(new Event("resume"));
		doc.dispatchEvent(new Event("visibilitychange"));
		await advance();
		expect(connection.status.peek()).toBe("connecting");
		expect(dials).toBe(1);
		// And once it is in flight, though not so long that the attempt hedges with a second transport.
		await fire(doc, "resume");
		await fire(doc, "visibilitychange");
		await fire(win, "pageshow");
		connection.retry();
		await advance();
		expect(dials).toBe(1);
	} finally {
		connection.close();
	}
});

/** Send GOAWAY naming `uri` from the server side of a session. */
async function goaway(server: MockTransport, uri: string): Promise<void> {
	const stream = await Stream.open(server, { version: Lite.Version.DRAFT_06 });
	await stream.writer.u53(Lite.StreamId.Goaway);
	await new Lite.Goaway(uri).encode(stream.writer, Lite.Version.DRAFT_06);
}

/** Every stop past a failed first connection: how the loop gets there, and whether `retry()` helps. */
const stops: Record<string, { retries: boolean; stop: () => Promise<Connection> }> = {
	"an ended auth handle": {
		retries: false,
		async stop() {
			relay = "up";
			const connection = new Connection({ url, share: false });
			await advance();
			defined(connection.auth.peek()).abort(new Error("signed out"));
			defined(servers[0]).close();
			return connection;
		},
	},
	"a refused GOAWAY redirect": {
		retries: false,
		async stop() {
			relay = "up";
			const connection = new Connection({ url, share: false });
			await advance();
			await goaway(defined(servers[0]), "https://elsewhere.example/");
			return connection;
		},
	},
	"an expired retry window": {
		retries: true,
		async stop() {
			relay = "up";
			const connection = new Connection({ url, backoff: { timeout: Duration.secs(5) } });
			await advance();
			relay = "unreachable";
			defined(servers[0]).close();
			return connection;
		},
	},
	"a dial its signer refused": {
		retries: true,
		async stop() {
			const tokens = new Connection.Dials();
			const connection = new Connection({ url, tokens });
			(await tokens.next())?.fail(new Error("signed out"));
			void tokens.next().then((dial) => dial?.present([]));
			return connection;
		},
	},
};

for (const [name, { retries, stop }] of Object.entries(stops)) {
	test(`${name} stays stopped across every page event, and retry() ${retries ? "dials" : "leaves it"}`, async () => {
		const connection = await stop();
		let unsubscribe: (() => void) | undefined;
		try {
			await advance(LONG);
			const stopped = connection.error.peek();
			expect(stopped).toBeDefined();
			const statuses: string[] = [];
			unsubscribe = connection.status.subscribe((status) => statuses.push(status));
			for (const [event, comeBack] of Object.entries(returns)) {
				expect(await dialed(comeBack), event).toBe(0);
				expect(statuses, event).toEqual([]);
				expect(connection.error.peek(), event).toBe(stopped);
			}

			relay = "up";
			expect(await dialed(() => connection.retry())).toBe(retries ? 1 : 0);
			expect(connection.status.peek()).toBe(retries ? "connected" : "disconnected");
			expect(connection.error.peek()).toBe(retries ? undefined : stopped);
			expect(statuses).toEqual(retries ? ["connecting", "connected"] : []);
		} finally {
			unsubscribe?.();
			connection.close();
		}
	});
}

test("retry() cuts the backoff short and restarts its delay and window", async () => {
	relay = "up";
	const connection = new Connection({
		url,
		backoff: {
			initial: Duration.secs(1),
			multiplier: 100,
			max: Duration.secs(100),
			timeout: Duration.secs(150),
		},
	});
	try {
		await advance();
		relay = "unreachable";
		defined(servers[0]).close();
		// One failed redial, then a wait of 25 to 100 s.
		await advance(1000);
		expect(dials).toBe(2);
		await advance(20_000);
		expect(dials).toBe(2);

		connection.retry();
		connection.retry();
		await advance();
		expect(dials).toBe(3);
		// Once that fails, the next wait is the initial one again, not the escalated one.
		await advance(FAILED + 1000);
		expect(dials).toBe(4);
		expect(connection.error.peek()).toBeUndefined();

		// 132 s into the fresh window, past where the first would have ended.
		await advance(130_000);
		expect(connection.error.peek()).toBeUndefined();
		await advance(LONG);
		expect(connection.error.peek()).toBeDefined();
	} finally {
		connection.close();
	}
});

test("retry() does nothing while a restarting relay's draining session still serves", async () => {
	relay = "up";
	const connection = new Connection({ url, backoff: { initial: Duration.secs(10), multiplier: 1 } });
	try {
		await advance();
		// A young session's empty GOAWAY redials after the backoff, serving from the old one until then.
		await goaway(defined(servers[0]), "");
		await advance();
		expect(connection.status.peek()).toBe("connected");
		connection.retry();
		await advance(1000);
		expect(dials).toBe(1);
		await advance(10_000);
		expect(dials).toBe(2);
		expect(connection.status.peek()).toBe("connected");
	} finally {
		connection.close();
	}
});

test("retry() does nothing while closed, disabled, without a URL, or offering unknown versions", async () => {
	const idle = new Connection({ share: false });
	const disabled = new Connection({ url, enabled: false });
	const closed = new Connection({ url });
	const versions = new Signal<readonly string[] | undefined>(["moq-lite-99"]);
	const unknown = new Connection({ url, versions });
	closed.close();
	try {
		expect(
			await dialed(() => {
				for (const connection of [idle, disabled, closed, unknown]) connection.retry();
			}),
		).toBe(0);
		expect(unknown.error.peek()).toBeDefined();
	} finally {
		for (const connection of [idle, disabled, unknown]) connection.close();
	}
});

test("retry() from one handle recovers every handle sharing the connection", async () => {
	const first = new Connection({ url });
	const second = new Connection({ url });
	try {
		await advance(FAILED);
		expect(dials).toBe(1);
		expect(second.error.peek()).toBeDefined();

		relay = "silent";
		first.retry();
		await advance();
		expect(dials).toBe(2);
		expect(second.status.peek()).toBe("connecting");
		expect(second.error.peek()).toBeUndefined();

		// Neither handle disturbs the dial in flight.
		first.retry();
		second.retry();
		await advance();
		expect(dials).toBe(2);
	} finally {
		first.close();
		second.close();
	}
});

test("a recovered connection rejoins the pool and connects its handles", async () => {
	const first = new Connection({ url });
	const second = new Connection({ url });
	await advance(FAILED);
	relay = "up";
	second.retry();
	await advance();
	expect(first.status.peek()).toBe("connected");
	expect(second.status.peek()).toBe("connected");
	expect(first.origin.peek()).toBe(second.origin.peek());

	// Later handles join it, through the linger window too.
	const third = new Connection({ url });
	for (const handle of [first, second, third]) handle.close();
	const fourth = new Connection({ url });
	await advance(LINGER);
	expect(fourth.status.peek()).toBe("connected");
	expect(dials).toBe(2);
	fourth.close();
});

for (const released of ["older", "newer"] as const) {
	test(`a connection recovering behind a newer one keeps only its own handles, releasing the ${released} first`, async () => {
		const older = new Connection({ url });
		await advance(FAILED);
		// The older one stopped, so this handle dials fresh.
		relay = "up";
		const newer = new Connection({ url });
		await advance();
		expect(dials).toBe(2);
		older.retry();
		await advance();
		expect(dials).toBe(3);
		expect(older.status.peek()).toBe("connected");
		expect(older.origin.peek()).not.toBe(newer.origin.peek());

		// The newer one still owns the key.
		const joined = new Connection({ url });
		await advance();
		expect(joined.origin.peek()).toBe(newer.origin.peek());
		joined.close();

		const [gone, kept] = released === "older" ? [older, newer] : [newer, older];
		const origin = gone.origin.peek();
		gone.close();
		await advance(LINGER);
		expect(defined(origin).closed.peek()).toBeDefined();
		expect(kept.status.peek()).toBe("connected");

		// Releasing the older never evicts the newer; releasing the newer frees the key.
		const next = new Connection({ url });
		await advance();
		expect(next.status.peek()).toBe("connected");
		expect(next.origin.peek() === newer.origin.peek()).toBe(released === "older");
		expect(dials).toBe(released === "older" ? 3 : 4);
		kept.close();
		next.close();
	});
}
