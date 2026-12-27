import { describe, expect, onTestFinished, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Session } from "./session.ts";
import {
	openWebSocketStream,
	type WebSocketConstructor,
	type WebSocketLike,
	WebSocketStream,
} from "./web-socket-stream.ts";

/** A scriptable WebSocket stand-in implementing the bits the ponyfill uses. */
class FakeWebSocket implements WebSocketLike {
	static last: FakeWebSocket | undefined;

	binaryType = "blob";
	bufferedAmount = 0;
	readyState = 0; // CONNECTING
	protocol: string;
	extensions = "";
	sent: Array<string | ArrayBufferLike | ArrayBufferView> = [];
	closeArgs: { code?: number; reason?: string } | undefined;

	onopen: ((ev: unknown) => void) | null = null;
	onmessage: ((ev: { data: unknown }) => void) | null = null;
	onerror: ((ev: unknown) => void) | null = null;
	onclose: ((ev: { code?: number; reason?: string }) => void) | null = null;

	readonly url: string;

	constructor(url: string, protocols?: string | string[]) {
		this.url = url;
		this.protocol = Array.isArray(protocols) ? (protocols[0] ?? "") : (protocols ?? "");
		FakeWebSocket.last = this;
	}

	send(data: string | ArrayBufferLike | ArrayBufferView): void {
		this.sent.push(data);
		this.bufferedAmount += typeof data === "string" ? data.length : data.byteLength;
	}
	close(code?: number, reason?: string): void {
		this.closeArgs = { code, reason };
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

const ctor = FakeWebSocket as unknown as WebSocketConstructor;

/** A Manual clock for this test, since the ponyfill polls `bufferedAmount` on a timer. */
function manual(): Manual {
	const clock = new Manual();
	const installed = clock.install();
	onTestFinished(() => installed.close());
	return clock;
}

/** Long enough for the ponyfill to poll `bufferedAmount` many times. */
const POLLS = Duration.millis(1000);

describe("WebSocketStream ponyfill", () => {
	test("opened resolves with streams and negotiated protocol", async () => {
		const wss = new WebSocketStream("wss://x/y", { webSocket: ctor, protocols: ["p1"] });
		const ws = FakeWebSocket.last as FakeWebSocket;
		expect(ws.binaryType).toBe("arraybuffer");
		ws.open();
		const { readable, writable, protocol } = await wss.opened;
		expect(protocol).toBe("p1");
		expect(readable).toBeInstanceOf(ReadableStream);
		expect(writable).toBeInstanceOf(WritableStream);
	});

	test("incoming binary (ArrayBuffer) and text surface on the readable", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.open();
		const { readable } = await wss.opened;
		const reader = readable.getReader();

		ws.message(new Uint8Array([1, 2, 3]).buffer);
		ws.message("hello");

		const a = await reader.read();
		const b = await reader.read();
		expect(a.value).toEqual(new Uint8Array([1, 2, 3]));
		expect(b.value).toBe("hello");
	});

	test("a message arriving after the readable is cancelled is dropped", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.open();
		const { readable } = await wss.opened;
		await readable.cancel();
		expect(ws.closeArgs).toBeDefined();

		// The socket is only closing, so frames already in flight still arrive.
		expect(() => ws.message(new Uint8Array([1]).buffer)).not.toThrow();
		expect(() => ws.message("late")).not.toThrow();
	});

	test("writes are sent and backpressure follows bufferedAmount", async () => {
		const clock = manual();
		const wss = new WebSocketStream("wss://x", { webSocket: ctor, highWaterMark: 100 });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.open();
		const { writable } = await wss.opened;
		const writer = writable.getWriter();

		// Under the mark: write resolves immediately.
		await writer.write(new Uint8Array([1]));
		expect(ws.sent.length).toBe(1);

		// Over the mark: the next write's drain keeps `ready` pending until it falls.
		ws.bufferedAmount = 1000;
		const pending = writer.write(new Uint8Array([2]));
		let settled = false;
		void pending.then(() => {
			settled = true;
		});
		await clock.advance(POLLS);
		expect(settled).toBe(false); // still backpressured
		expect(ws.sent.length).toBe(2); // but the bytes were already sent

		ws.bufferedAmount = 0; // drained
		await clock.drive(pending);
		expect(settled).toBe(true);
	});

	test("a chunk over shared memory is sent as an ArrayBuffer-backed copy", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.open();
		const writer = (await wss.opened).writable.getWriter();

		const shared = new Uint8Array(new SharedArrayBuffer(4), 1, 2);
		shared.set([7, 8]);
		await writer.write(shared);
		const sent = ws.sent[0] as Uint8Array;
		expect(sent.buffer).toBeInstanceOf(ArrayBuffer);
		expect(Array.from(sent)).toEqual([7, 8]);

		const owned = new Uint8Array([9]);
		await writer.write(owned);
		expect(ws.sent[1]).toBe(owned);
	});

	test("only a backlog past the mark is backpressure, not a write in flight", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor, highWaterMark: 100 });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.open();
		const { writable } = await wss.opened;
		const writer = writable.getWriter();

		// A write in flight under the mark leaves room, so a datagram behind it still goes.
		const writes = [writer.write(new Uint8Array(40))];
		expect(writer.desiredSize).toBeGreaterThan(0);
		// A burst counts the bytes still queued behind it with what the socket buffers.
		writes.push(writer.write(new Uint8Array(40)));
		expect(writer.desiredSize).toBeGreaterThan(0);
		writes.push(writer.write(new Uint8Array(40)));
		expect(writer.desiredSize).toBe(0);

		ws.bufferedAmount = 0;
		await Promise.all(writes);
		expect(writer.desiredSize).toBeGreaterThan(0);
	});

	test("setHighWaterMark resizes backpressure live (mid-drain)", async () => {
		const clock = manual();
		const wss = new WebSocketStream("wss://x", { webSocket: ctor, highWaterMark: 100 });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.open();
		const { writable } = await wss.opened;
		const writer = writable.getWriter();

		ws.bufferedAmount = 500; // over the 100-byte mark
		const pending = writer.write(new Uint8Array([1]));
		let settled = false;
		void pending.then(() => {
			settled = true;
		});
		await clock.advance(POLLS);
		expect(settled).toBe(false); // backpressured at 100

		// Raise the mark above the buffered amount - the in-progress drain resolves
		// without bufferedAmount having to change.
		wss.setHighWaterMark(1000);
		expect(wss.highWaterMark).toBe(1000);
		await clock.drive(pending);
		expect(settled).toBe(true);
	});

	test("close resolves the closed promise and shuts the readable", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.open();
		const { readable } = await wss.opened;
		const reader = readable.getReader();

		ws.fireClose(1000, "bye");
		const info = await wss.closed;
		expect(info).toEqual({ closeCode: 1000, reason: "bye" });
		expect((await reader.read()).done).toBe(true);
	});

	test("error before open rejects opened", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.error();
		await expect(wss.opened).rejects.toThrow();
	});

	test("error before open preserves the underlying error and code", async () => {
		const cause = Object.assign(new Error("connect failed"), { code: "ECONNREFUSED" });
		const source = Object.assign(new Error("fetch failed"), { cause });
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.error(new ErrorEvent("error", { error: source }));

		const error = (await wss.opened.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("WebSocket connection error: fetch failed (connect failed (ECONNREFUSED))");
		expect(error.cause).toBe(source);
	});

	test("error details do not leak a URL query into the error or cause", async () => {
		const wss = new WebSocketStream("wss://relay.example/Luke's-room(1)?jwt=SECRET", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.error(
			new ErrorEvent("error", {
				error: new Error("WebSocket connection to 'wss://relay.example/Luke's-room(1)?jwt=SECRET' failed"),
			}),
		);

		const error = (await wss.opened.catch((error: unknown) => error)) as Error;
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
				const wss = WebSocketStream.adopt(socket);
				socket.error(new ErrorEvent("error", { error: new Error(detail) }));

				const error = (await wss.opened.catch((error: unknown) => error)) as Error;
				expect(error.message).toBe(`WebSocket connection error: ${expected}`);
				expect((error.cause as Error).message).toBe(expected);
			}
		});
	}

	test("redacting an unquoted URL keeps the error's code and cause", async () => {
		const wss = new WebSocketStream("wss://relay.example/?jwt=SECRET", { webSocket: ctor });
		const cause = Object.assign(new Error("refused"), { code: "ECONNREFUSED" });
		const error = new Error("cannot reach wss://relay.example/?jwt=SECRET", { cause });
		(FakeWebSocket.last as FakeWebSocket).error(new ErrorEvent("error", { error }));

		await expect(wss.opened).rejects.toThrow(
			"WebSocket connection error: cannot reach wss://relay.example (refused (ECONNREFUSED))",
		);
	});

	test("error before open uses an ErrorEvent message", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.error(new ErrorEvent("error", { message: "certificate has expired" }));

		await expect(wss.opened).rejects.toThrow("WebSocket connection error: certificate has expired");
	});

	test("error before open uses the opaque browser fallback", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.error(new Event("error"));

		const error = (await wss.opened.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("WebSocket connection error");
	});

	test("error before open keeps the empty built-in WebSocket fallback", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.error(new ErrorEvent("error", { error: new TypeError(), message: "" }));

		const error = (await wss.opened.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("WebSocket connection error");
	});

	test("close before open preserves the close code and reason", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.onclose?.({ code: 4001, reason: "unauthorized" });

		const error = (await wss.opened.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("WebSocket closed (code 4001: unauthorized)");
	});

	test("close without code or reason reports abnormal close code", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.onclose?.({});

		const error = (await wss.opened.catch((error: unknown) => error)) as Error;
		expect(error.message).toBe("WebSocket closed (code 1006)");
	});

	test("close() guards invalid WebSocket close codes", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;

		wss.close({ closeCode: 0, reason: "nope" }); // 0 is invalid → bare close
		expect(ws.closeArgs).toEqual({ code: undefined, reason: undefined });

		ws.closeArgs = undefined;
		const wss2 = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws2 = FakeWebSocket.last as FakeWebSocket;
		wss2.close({ closeCode: 1000, reason: "ok" }); // valid → forwarded
		expect(ws2.closeArgs).toEqual({ code: 1000, reason: "ok" });
	});

	test("closing the writable closes the underlying socket", async () => {
		const wss = new WebSocketStream("wss://x", { webSocket: ctor });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.open();
		const { writable } = await wss.opened;
		await writable.getWriter().close();
		expect(ws.closeArgs).toBeDefined();
	});

	test("writes reject once the peer closes or the socket errors", async () => {
		for (const [end, expected] of [
			[(ws: FakeWebSocket) => ws.fireClose(1000, "bye"), "WebSocket closed (code 1000: bye)"],
			[(ws: FakeWebSocket) => ws.error(), undefined],
		] as const) {
			const wss = new WebSocketStream("wss://x", { webSocket: ctor });
			const ws = FakeWebSocket.last as FakeWebSocket;
			ws.open();
			const writer = (await wss.opened).writable.getWriter();
			end(ws);
			const write = writer.write(new Uint8Array(1));
			if (expected) await expect(write).rejects.toThrow(expected);
			else await expect(write).rejects.toThrow();
			expect(ws.sent).toHaveLength(0);
		}
	});

	test.each(["new", "backpressured"])(
		"a %s write during CLOSING rejects after the peer's close event",
		async (kind) => {
			const clock = manual();
			const wss = new WebSocketStream("wss://x", { webSocket: ctor, highWaterMark: 1 });
			const ws = FakeWebSocket.last as FakeWebSocket;
			ws.open();
			const writer = (await wss.opened).writable.getWriter();
			const events: string[] = [];
			void wss.closed.then(() => events.push("closed"));

			if (kind === "new") ws.readyState = 2;
			const write = writer.write(new Uint8Array(2));
			void write.then(
				() => events.push("written"),
				() => events.push("rejected"),
			);
			await clock.advance(Duration.ZERO);
			ws.readyState = 2; // CLOSING
			await clock.advance(POLLS);
			expect(ws.sent).toHaveLength(kind === "new" ? 0 : 1);
			expect(events).toEqual([]);

			ws.fireClose(4001, "peer shutdown");
			expect(await wss.closed).toEqual({ closeCode: 4001, reason: "peer shutdown" });
			await expect(write).rejects.toThrow();
			expect(events).toEqual(["closed", "rejected"]);
		},
	);

	test("a close removes the abort listener", async () => {
		const abort = new AbortController();
		const wss = new WebSocketStream("wss://x", { webSocket: ctor, signal: abort.signal });
		const ws = FakeWebSocket.last as FakeWebSocket;
		ws.open();
		ws.fireClose();
		await wss.closed;
		abort.abort();
		expect(ws.closeArgs).toBeUndefined();
	});

	test("a real peer's close rejects later writes", async () => {
		// A literal address skips getaddrinfo, which blocks this thread for up to 5 s when the host's nscd stalls.
		const server = Bun.serve({
			hostname: "127.0.0.1",
			port: 0,
			fetch: (req, srv) => (srv.upgrade(req) ? undefined : new Response("no", { status: 400 })),
			websocket: { open: (sock) => sock.close(1000, "bye"), message: () => {} },
		});
		onTestFinished(() => server.stop(true));
		const wss = new WebSocketStream(`ws://127.0.0.1:${server.port}`);
		const { writable } = await wss.opened;
		const writer = writable.getWriter();
		await wss.closed;
		await expect(writer.write(new Uint8Array(1024))).rejects.toThrow();
	});

	test("openWebSocketStream uses the ponyfill when there's no native global", () => {
		const wss = openWebSocketStream("wss://x", { webSocket: ctor });
		expect(wss).toBeInstanceOf(WebSocketStream);
	});
});

describe("native WebSocketStream", () => {
	test("close info passes through and settles with defaults for omitted fields", async () => {
		const closed = Promise.withResolvers<{ closeCode?: number; reason?: string }>();
		const sent: unknown[] = [];
		class Native {
			url: string;
			opened = new Promise(() => {});
			closed = closed.promise;
			constructor(url: string) {
				this.url = url;
			}
			close(info?: unknown) {
				sent.push(info);
			}
		}
		const global = globalThis as { WebSocketStream?: unknown };
		const previous = global.WebSocketStream;
		global.WebSocketStream = Native;
		onTestFinished(() => {
			global.WebSocketStream = previous;
		});

		const wss = openWebSocketStream("wss://x");
		wss.close({ closeCode: 4001, reason: "bye" });
		expect(sent).toEqual([{ closeCode: 4001, reason: "bye" }]);
		closed.resolve({});
		expect(await wss.closed).toEqual({ closeCode: 1006, reason: "" });
	});
});

describe("socket types", () => {
	test("a platform WebSocket is accepted without a cast, and WebSocketLike still forwards any bytes", () => {
		// Compile-time checks: Deno and the DOM type their sockets as `WebSocket`, and
		// code holding a `WebSocketLike` may send a plain `Uint8Array`.
		const accept = (ws: WebSocket) => Session.accept(ws, { protocol: "qmux-02.moq-lite-04" });
		const forward = (ws: WebSocketLike, bytes: Uint8Array) => ws.send(bytes);
		expect(accept).toBeFunction();
		expect(forward).toBeFunction();
	});
});

describe("WebSocketStream.adopt", () => {
	/** A socket handed over by a server after the upgrade: already OPEN, with the
	 *  subprotocol chosen during the handshake. */
	function accepted(protocol = "p1"): FakeWebSocket {
		const ws = new FakeWebSocket("wss://x/y", protocol);
		ws.readyState = 1; // OPEN
		return ws;
	}

	test("an already-open socket resolves opened without an onopen event", async () => {
		// The server's socket opened before we ever saw it, so `onopen` has already
		// fired (or never will). Waiting for it would hang the session forever.
		const wss = WebSocketStream.adopt(accepted());
		const { protocol } = await wss.opened;
		expect(protocol).toBe("p1");
	});

	test("adopted sockets carry data both ways", async () => {
		const ws = accepted();
		const wss = WebSocketStream.adopt(ws);
		const { readable, writable } = await wss.opened;

		await writable.getWriter().write(new Uint8Array([1, 2, 3]));
		expect(ws.sent).toEqual([new Uint8Array([1, 2, 3])]);

		ws.message(new Uint8Array([4, 5]).buffer);
		const { value } = await readable.getReader().read();
		expect(value).toEqual(new Uint8Array([4, 5]));
	});

	test("url and binaryType come off the adopted socket", async () => {
		const ws = accepted();
		const wss = WebSocketStream.adopt(ws);
		expect(wss.url).toBe("wss://x/y");
		expect(ws.binaryType).toBe("arraybuffer");
	});

	test("a socket still connecting waits for onopen", async () => {
		// Deno hands back a CONNECTING socket: the upgrade response hasn't been
		// written yet. Settling `opened` from readyState here would be premature.
		const ws = new FakeWebSocket("wss://x/y", "p1");
		const wss = WebSocketStream.adopt(ws);
		let opened = false;
		void wss.opened.then(() => {
			opened = true;
		});
		await yieldNow();
		expect(opened).toBe(false);

		ws.open();
		await wss.opened;
		expect(opened).toBe(true);
	});

	test("adopting a closed socket rejects opened rather than hanging", async () => {
		const ws = new FakeWebSocket("wss://x/y", "p1");
		ws.readyState = 3; // CLOSED
		const wss = WebSocketStream.adopt(ws);
		expect(wss.opened).rejects.toThrow(/already closed/);
		expect(await wss.closed).toEqual({ closeCode: 1006, reason: "" });
	});

	test("adopting a closing socket reports the close event's code and reason", async () => {
		const ws = new FakeWebSocket("wss://x/y", "p1");
		ws.readyState = 2; // CLOSING
		const wss = WebSocketStream.adopt(ws);
		ws.fireClose(4000, "bye");
		expect(await wss.closed).toEqual({ closeCode: 4000, reason: "bye" });
	});

	test("backpressure applies to an adopted socket", async () => {
		const clock = manual();
		const ws = accepted();
		ws.bufferedAmount = 100;
		const wss = WebSocketStream.adopt(ws, { highWaterMark: 10 });
		expect(wss.highWaterMark).toBe(10);

		const { writable } = await wss.opened;
		let written = false;
		const write = writable
			.getWriter()
			.write(new Uint8Array([1]))
			.then(() => {
				written = true;
			});
		await clock.advance(POLLS);
		expect(written).toBe(false); // parked until the buffer drains

		ws.bufferedAmount = 0;
		await clock.drive(write);
		expect(written).toBe(true);
	});
});
