import { beforeEach, describe, expect, onTestFinished, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import type { WebSocket as WsWebSocket } from "ws";
import { SendScheduler } from "./scheduler.ts";
import { Session } from "./session.ts";
import { type WebSocketLike, WebSocketSink } from "./socket.ts";

class FakeWebSocket implements WebSocketLike {
	binaryType = "blob";
	bufferedAmount = 0;
	readyState = 0; // CONNECTING
	protocol: string;
	extensions = "";
	sent: Array<string | ArrayBufferLike | ArrayBufferView> = [];

	onopen: ((ev: unknown) => void) | null = null;
	onmessage: ((ev: { data: unknown }) => void) | null = null;
	onerror: ((ev: unknown) => void) | null = null;
	onclose: ((ev: { code?: number; reason?: string }) => void) | null = null;

	readonly url: string;

	constructor(url: string, protocols?: string | string[]) {
		this.url = url;
		this.protocol = Array.isArray(protocols) ? (protocols[0] ?? "") : (protocols ?? "");
	}

	send(data: string | ArrayBufferLike | ArrayBufferView): void {
		this.sent.push(data);
		this.bufferedAmount += typeof data === "string" ? data.length : data.byteLength;
	}
	close(): void {
		this.readyState = 3; // CLOSED
	}

	// Test helpers
	open() {
		this.readyState = 1; // OPEN
		this.onopen?.({});
	}
	message(data: unknown) {
		this.onmessage?.({ data });
	}
	error(event: unknown = {}) {
		this.onerror?.(event);
	}
	fireClose(code = 1000, reason = "") {
		this.readyState = 3;
		this.onclose?.({ code, reason });
	}
}

let clock: Manual;
beforeEach(() => {
	clock = new Manual();
	const installed = clock.install();
	onTestFinished(() => installed.close());
});

describe("socket types", () => {
	test("every platform WebSocket and any adapter that takes bytes fit without a cast", () => {
		// Compile-time checks. This is the DOM's global `WebSocket`, and `js/common/smoke.ts` checks Node's and Bun's.
		const accept = (ws: WebSocket) => Session.accept(ws, { protocol: "qmux-02.moq-lite-04" });
		const dial = (ws: WebSocket) => new Session(ws);
		const dom = (ws: WebSocket): WebSocketLike => ws;
		const node = (ws: WsWebSocket): WebSocketLike => ws;
		type Adapter<Data> = Omit<WebSocketLike, "send"> & { send(data: Data): void };
		const bytes = (ws: Adapter<Uint8Array>): WebSocketLike => ws;
		const any = (ws: Adapter<string | ArrayBufferLike | ArrayBufferView>): WebSocketLike => ws;
		// @ts-expect-error A session sends only bytes, so a socket that refuses them is no socket.
		const text = (ws: Adapter<string>): WebSocketLike => ws;
		// @ts-expect-error The platform refuses a view over shared memory.
		const shared = (ws: WebSocketLike, bytes: Uint8Array<SharedArrayBuffer>) => ws.send(bytes);
		for (const check of [accept, dial, dom, node, bytes, any, text, shared]) expect(check).toBeFunction();
	});
});

describe("WebSocket failures", () => {
	test("error before open rejects ready", async () => {
		const ws = new FakeWebSocket("wss://x");
		const session = new Session(ws);

		ws.error();
		await expect(session.ready).rejects.toThrow();
	});

	test("error before open preserves the underlying error and code", async () => {
		const cause = Object.assign(new Error("connect failed"), { code: "ECONNREFUSED" });
		const source = Object.assign(new Error("fetch failed"), { cause });
		const ws = new FakeWebSocket("wss://x");
		const session = new Session(ws);

		ws.error(new ErrorEvent("error", { error: source }));

		const error = (await session.ready.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("WebSocket connection error: fetch failed (connect failed (ECONNREFUSED))");
		expect(error.cause).toBe(source);
	});

	test("error details do not leak a URL query into the error or cause", async () => {
		const ws = new FakeWebSocket("wss://relay.example/Luke's-room(1)?jwt=SECRET");
		const session = new Session(ws);

		ws.error(
			new ErrorEvent("error", {
				error: new Error("WebSocket connection to 'wss://relay.example/Luke's-room(1)?jwt=SECRET' failed"),
			}),
		);

		const error = (await session.ready.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("WebSocket connection error: WebSocket connection to 'wss://relay.example' failed");
		expect((error.cause as Error).message).not.toContain("SECRET");
	});

	// An adopted socket may not know its URL, so the details are all there is to go on.
	for (const source of ["wss://relay.example/my room?jwt=SECRET", ""]) {
		test(`error details redact every URL for a socket of ${source ? "a known" : "an unknown"} URL`, async () => {
			const unknown = source ? "wss://relay.example" : "[redacted URL]";
			for (const [detail, expected] of [
				["'wss://relay.example/room?jwt=SECRET' failed", "'wss://relay.example' failed"],
				["'wss://relay.example/my room?jwt=SECRET' failed", "'wss://relay.example' failed"],
				['"WSS://user:SECRET@relay.example/a b" failed', '"wss://relay.example" failed'],
				["'wss://relay.example/room?to=https://SECRET.example/live' failed", "'wss://relay.example' failed"],
				["'wss://relay.example/Luke's room?jwt=SECRET", "'wss://relay.example"],
				[
					"'wss://a.example/a' or \"wss://b.example/b\" failed",
					"'wss://a.example' or \"wss://b.example\" failed",
				],
				["'wss://u:SECRET@relay.example:bad/room' failed", `'${unknown}' failed`],
				// Unquoted, nothing says where the URL ends.
				[
					"cannot reach wss://relay.example/room?to=https://SECRET.example/live",
					"cannot reach wss://relay.example",
				],
				[
					"cannot reach wss://relay.example/my room?auth=Bearer SECRET failed",
					"cannot reach wss://relay.example",
				],
				["cannot reach wss://relay.example/my SECRET room failed", "cannot reach wss://relay.example"],
				["cannot reach wss://user:SECRET SECRET@relay.example/", `cannot reach ${unknown}`],
				["connect ECONNREFUSED 127.0.0.1:443", "connect ECONNREFUSED 127.0.0.1:443"],
			] as const) {
				const socket = new FakeWebSocket(source);
				const session = new Session(socket);
				socket.error(new ErrorEvent("error", { error: new Error(detail) }));

				const error = (await session.ready.catch((error: unknown) => error)) as Error;
				expect(error.message).toBe(`WebSocket connection error: ${expected}`);
				expect((error.cause as Error).message).toBe(expected);
			}
		});
	}

	test("redacting an unquoted URL keeps the error's code and cause", async () => {
		const ws = new FakeWebSocket("wss://relay.example/?jwt=SECRET");
		const session = new Session(ws);
		const cause = Object.assign(new Error("refused"), { code: "ECONNREFUSED" });
		const error = new Error("cannot reach wss://relay.example/?jwt=SECRET", { cause });
		ws.error(new ErrorEvent("error", { error }));

		await expect(session.ready).rejects.toThrow(
			"WebSocket connection error: cannot reach wss://relay.example (refused (ECONNREFUSED))",
		);
	});

	test("error before open uses an ErrorEvent message", async () => {
		const ws = new FakeWebSocket("wss://x");
		const session = new Session(ws);

		ws.error(new ErrorEvent("error", { message: "certificate has expired" }));

		await expect(session.ready).rejects.toThrow("WebSocket connection error: certificate has expired");
	});

	test("error before open uses the opaque browser fallback", async () => {
		const ws = new FakeWebSocket("wss://x");
		const session = new Session(ws);

		ws.error(new Event("error"));

		const error = (await session.ready.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("WebSocket connection error");
	});

	test("error before open keeps the empty built-in WebSocket fallback", async () => {
		const ws = new FakeWebSocket("wss://x");
		const session = new Session(ws);

		ws.error(new ErrorEvent("error", { error: new TypeError(), message: "" }));

		const error = (await session.ready.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("WebSocket connection error");
	});

	test("close before open preserves the close code and reason", async () => {
		const ws = new FakeWebSocket("wss://x");
		const session = new Session(ws);

		ws.onclose?.({ code: 4001, reason: "unauthorized" });

		const error = (await session.ready.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("Connection closed: 4001 unauthorized");
	});

	test("close without code or reason reports abnormal close code", async () => {
		const ws = new FakeWebSocket("wss://x");
		const session = new Session(ws);

		ws.onclose?.({});

		const error = (await session.ready.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("Connection closed: 1006");
	});
});

test("adoption waits for CONNECTING and respects a sliced binary view", async () => {
	const ws = new FakeWebSocket("wss://example.test", "qmux-01");
	const session = Session.accept(ws);
	expect(ws.binaryType).toBe("arraybuffer");
	await clock.advance(Duration.ZERO);
	expect(ws.sent).toHaveLength(0);
	ws.open();
	const record = new Uint8Array([99, 0xff, 0x51, 0x53, 0x30, 0x0d, 0x0a, 0x0d, 0x0a, 0, 99]);
	ws.message(new DataView(record.buffer, 1, 9));
	await session.ready;
	expect(ws.sent).toHaveLength(1);
	session.close();
});

test("a CLOSED socket fails immediately", async () => {
	const ws = new FakeWebSocket("wss://example.test");
	ws.readyState = 3;
	const session = Session.accept(ws);
	await expect(session.ready).rejects.toThrow("WebSocket is already closed");
	await expect(session.closed).rejects.toThrow("WebSocket is already closed");
});

test("a CLOSING socket waits for the close event", async () => {
	const ws = new FakeWebSocket("wss://example.test");
	ws.readyState = 2;
	const session = Session.accept(ws);
	ws.fireClose(4000, "bye");
	await expect(session.ready).rejects.toThrow("4000 bye");
	await expect(session.closed).rejects.toThrow("4000 bye");
});

test("send copies only shared memory and observes the exact high-water mark", () => {
	const ws = new FakeWebSocket("wss://example.test");
	ws.open();
	const sink = new WebSocketSink(ws, 2);
	const shared = new Uint8Array(new SharedArrayBuffer(4), 1, 2);
	shared.set([7, 8]);
	expect(sink.write(shared)).toBeUndefined();
	const sent = ws.sent[0] as Uint8Array;
	expect(sent.buffer).toBeInstanceOf(ArrayBuffer);
	expect(Array.from(sent)).toEqual([7, 8]);
	expect(sink.ready()).toBeUndefined();
	const owned = new Uint8Array([9]);
	expect(sink.write(owned)).toBeUndefined();
	expect(ws.sent[1]).toBe(owned);
	expect(sink.wantsMore()).toBe(false);
});

for (const event of ["poll", "message", "resize"] as const) {
	test(`a blocked handshake wakes on ${event}`, async () => {
		const ws = new FakeWebSocket("wss://example.test", "qmux-01");
		ws.open();
		ws.bufferedAmount = 100;
		const session = Session.accept(ws, { sendBufferSize: 10 });
		await clock.advance(Duration.millis(100));
		expect(ws.sent).toHaveLength(0);
		if (event === "resize") session.setSendBufferSize(100);
		else ws.bufferedAmount = 0;
		if (event === "message") ws.message(new Uint8Array());
		if (event === "poll") await clock.advance(Duration.millis(10));
		else await yieldNow();
		expect(ws.sent).toHaveLength(1);
		ws.fireClose(4000, "done");
		await expect(session.closed).rejects.toThrow("4000 done");
	});
}

test("an enqueue rechecks the socket immediately and the final send needs no further drain", async () => {
	const ws = new FakeWebSocket("wss://example.test");
	ws.open();
	const sink = new WebSocketSink(ws, 1);
	const scheduler = new SendScheduler(sink);
	await scheduler.enqueueStream(1n, new Uint8Array(2));
	const queued = scheduler.enqueueStream(2n, new Uint8Array([2]));
	await yieldNow();
	expect(ws.sent).toHaveLength(1);
	ws.bufferedAmount = 0;
	scheduler.enqueueControl(new Uint8Array([3]));
	await queued;
	expect(ws.sent).toEqual([new Uint8Array(2), new Uint8Array([3]), new Uint8Array([2])]);
	ws.bufferedAmount = 0;
	await scheduler.close(new Error("closed"), new Uint8Array(10));
	expect(ws.sent).toHaveLength(4);
});

test("a failed send rejects the entire batch, future writes and flush", async () => {
	const ws = new FakeWebSocket("wss://example.test");
	ws.open();
	ws.send = () => {
		throw new Error("broken pipe");
	};
	const sink = new WebSocketSink(ws, 10);
	const scheduler = new SendScheduler(sink, { maxRecordSize: () => 10 });
	const batch = [1n, 2n].map((id) => scheduler.enqueueStream(id, new Uint8Array(1)));
	expect(await Promise.allSettled(batch)).toEqual(
		batch.map(() => ({ status: "rejected", reason: new Error("broken pipe") })),
	);
	await expect(sink.ready()).rejects.toThrow("broken pipe");
	await expect(sink.flush()).rejects.toThrow("broken pipe");
	expect(sink.wantsMore()).toBe(false);
});

test.each(["close", "error"])("a stalled write is released by %s while CLOSING", async (event) => {
	const ws = new FakeWebSocket("wss://example.test", "qmux-01");
	ws.open();
	ws.bufferedAmount = 11;
	const session = new Session(ws, { sendBufferSize: 10 });
	await clock.advance(Duration.ZERO);
	ws.readyState = 2;
	await clock.advance(Duration.millis(100));
	expect(ws.sent).toHaveLength(0);
	if (event === "close") ws.fireClose(4001, "shutdown");
	else ws.error({ message: "shutdown" });
	await expect(session.ready).rejects.toThrow("shutdown");
	await expect(session.closed).rejects.toThrow("shutdown");
});

test("a socket starting to close after a drain cannot acknowledge an unsent batch", async () => {
	const ws = new FakeWebSocket("wss://example.test");
	ws.open();
	ws.bufferedAmount = 11;
	const sink = new WebSocketSink(ws, 10);
	const scheduler = new SendScheduler(sink);
	const written = scheduler.enqueueStream(1n, new Uint8Array([2]));
	await yieldNow();
	ws.bufferedAmount = 0;
	sink.wake();
	ws.readyState = 2;
	await yieldNow();
	expect(ws.sent).toHaveLength(0);
	sink.fail(new Error("peer shutdown"));
	await expect(written).rejects.toThrow("peer shutdown");
});

test("hiding a tab rechecks a pending drain even when worker creation is forbidden", async () => {
	const original = Object.getOwnPropertyDescriptor(globalThis, "document");
	const worker = globalThis as { Worker?: unknown };
	const native = worker.Worker;
	const doc = Object.assign(new EventTarget(), { hidden: false });
	Object.defineProperty(globalThis, "document", { value: doc, configurable: true });
	let attempts = 0;
	worker.Worker = function Denied() {
		attempts++;
		throw new Error("worker-src");
	};
	try {
		const ws = new FakeWebSocket("wss://example.test");
		ws.open();
		ws.bufferedAmount = 11;
		const sink = new WebSocketSink(ws, 10);
		const ready = sink.ready();
		doc.hidden = true;
		doc.dispatchEvent(new Event("visibilitychange"));
		expect(attempts).toBe(1);
		await clock.advance(Duration.millis(10));
		ws.bufferedAmount = 0;
		await clock.advance(Duration.millis(10));
		await ready;
		expect(attempts).toBe(1);
	} finally {
		if (original) Object.defineProperty(globalThis, "document", original);
		else Reflect.deleteProperty(globalThis, "document");
		worker.Worker = native;
	}
});

test("a late ws error after closing during the handshake stays handled", async () => {
	const ws = new FakeWebSocket("wss://example.test");
	const session = new Session(ws);
	session.close();
	// Node's ws uses EventEmitter, which throws an error with no listener.
	const error = new Error("WebSocket was closed before the connection was established");
	if (!ws.onerror) throw error;
	ws.onerror({ error });
	expect(await session.closed).toEqual({ closeCode: 0, reason: "" });
	expect(ws.readyState).toBe(3);
});
