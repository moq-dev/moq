/** QMux datagrams, backpressure and reset handling in Chromium. */
import { expect, onTestFinished, test } from "bun:test";
import { createHash } from "node:crypto";
import { type Socket, createServer as tcpServer } from "node:net";
import { hostTime } from "@moq/clock/test";
import { chromium } from "playwright";
import * as Frame from "../../../../js/qmux/src/frame.ts";
import { Session, selectSubprotocol } from "../../../../js/qmux/src/index.ts";
import { VarInt } from "../../../../js/qmux/src/varint.ts";
import { BunSocket } from "../../../qmux/bun-socket.ts";
import { createServer } from "./fixture-server";
import { launch } from "./harness";

const PROTOCOL = "qmux-datagrams";
const COUNT = 100;

async function fixture() {
	const server = await createServer({
		configFile: false,
		root: `${import.meta.dir}/qmux-datagrams`,
		server: { host: "127.0.0.1", port: 0 },
	});
	await server.listen();
	onTestFinished(() => server.close());
	return server.resolvedUrls?.local[0] ?? "";
}

test("WebSocket sends every datagram written back to back", async () => {
	hostTime(); // a real socket server
	let accepted = Promise.withResolvers<Session>();
	const socket = Bun.serve<BunSocket>({
		port: 0,
		hostname: "127.0.0.1",
		fetch(req, server) {
			const protocol = selectSubprotocol(req.headers.get("sec-websocket-protocol"), {
				protocols: [PROTOCOL],
				versions: { [PROTOCOL]: "qmux-01" },
				requireProtocol: true,
			});
			if (!protocol) return new Response("no supported protocol", { status: 400 });
			const stream = new BunSocket(protocol);
			accepted.resolve(Session.accept(stream, { protocol }));
			if (server.upgrade(req, { data: stream, headers: { "sec-websocket-protocol": protocol } })) return;
			return new Response("upgrade failed", { status: 500 });
		},
		websocket: {
			open: (ws) => ws.data.attach(ws),
			message: (ws, message) => ws.data.onmessage?.({ data: message }),
			close: (ws, code, reason) => ws.data.finish(code, reason),
		},
	});
	const origin = await fixture();
	const browser = await launch();
	try {
		const page = await browser.newPage();
		const errors: string[] = [];
		page.on("pageerror", (error) => errors.push(error.message));
		await page.goto(origin);

		// Each write awaited, as WebTransport callers do, then all at once.
		for (const burst of [false, true]) {
			accepted = Promise.withResolvers<Session>();
			const sent = page.evaluate(
				async ([url, protocol, count, burst]) =>
					(await import(`${location.origin}/main.ts`)).run(url, protocol, count, burst),
				[`ws://127.0.0.1:${socket.port}/`, PROTOCOL, COUNT, burst] as const,
			);
			const session = await accepted.promise;
			const end = await session.incomingUnidirectionalStreams.getReader().read();
			await end.value?.getReader().read();
			await sent;

			// The socket is ordered, so every datagram the browser kept arrived ahead of the
			// stream that marks the end, and a clean close leaves them readable.
			session.close();
			const received: number[] = [];
			for await (const datagram of session.datagrams.readable) received.push(...datagram);
			expect({ burst, received }).toEqual({ burst, received: Array.from({ length: COUNT }, (_, i) => i) });
		}
		expect(errors).toEqual([]);
	} finally {
		await browser.close();
		socket.stop(true);
	}
}, 30_000);

// Leave more credit than can fit in the TCP queues so only WebSocket backpressure stops the writer.
const params = Frame.encode(
	{
		type: "transport_parameters",
		params: {
			...Frame.RECOMMENDED_TRANSPORT_PARAMS,
			initialMaxData: 1n << 40n,
			initialMaxStreamDataUni: 1n << 40n,
		},
	},
	"qmux-02",
);

test("a TCP reset during a backpressured upload rejects closed and leaves Chromium alive", async () => {
	hostTime();
	const origin = await fixture();
	let peer: Socket | undefined;
	const server = tcpServer((socket) => {
		peer = socket;
		let request = "";
		socket.on("data", function upgrade(bytes) {
			request += bytes.toString("ascii");
			// Only a browser upgrade request is expected. Cap it at Node's default header limit.
			if (request.length > 16 * 1024) throw new Error("oversized upgrade");
			if (!request.includes("\r\n\r\n")) return;
			socket.off("data", upgrade);
			socket.pause();
			const key = /^Sec-WebSocket-Key:\s*(\S+)/im.exec(request)?.[1];
			if (!key || !/^Sec-WebSocket-Protocol: .*qmux-02/im.test(request)) throw new Error("bad upgrade");
			const accept = createHash("sha1").update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest("base64");
			socket.write(
				"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n" +
					`Sec-WebSocket-Accept: ${accept}\r\nSec-WebSocket-Protocol: qmux-02\r\n\r\n`,
			);
			// One unmasked FIN + binary frame with a short payload.
			expect(params.byteLength).toBeLessThan(126);
			socket.write(Buffer.concat([Buffer.from([0x82, params.byteLength]), params]));
		});
	});
	await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
	onTestFinished(() => {
		peer?.destroy();
		server.close();
	});
	const address = server.address();
	if (!address || typeof address === "string") throw new Error("no TCP port");
	const browser = await launch();
	try {
		const page = await browser.newPage();
		let crashed = false;
		page.on("crash", () => {
			crashed = true;
		});
		await page.exposeFunction("reset", () => {
			if (!peer?.isPaused()) throw new Error("peer is still reading");
			peer.resetAndDestroy();
		});
		await page.goto(origin);
		const result = await page.evaluate(async (url) => {
			const { stall } = await import(`${location.origin}/main.ts`);
			return stall(url, Reflect.get(globalThis, "reset"));
		}, `ws://127.0.0.1:${address.port}/`);
		expect(result.queued).toBeGreaterThan(64 * 1024);
		expect(result).toMatchObject({ name: "WebTransportError", source: "session" });
		expect(await page.evaluate(() => true)).toBe(true);
		expect(crashed).toBe(false);
	} finally {
		await browser.close();
	}
}, 30_000);

test("a hidden Chromium tab drains a quiet upload ahead of its throttled timers", async () => {
	hostTime();
	const origin = await fixture();
	let received = 0;
	const server = Bun.serve({
		hostname: "127.0.0.1",
		port: 0,
		fetch(req, server) {
			if (server.upgrade(req, { headers: { "Sec-WebSocket-Protocol": "qmux-02" } })) return;
			return new Response("bad upgrade", { status: 400 });
		},
		websocket: {
			open(ws) {
				ws.send(params);
			},
			message(ws, data) {
				if (typeof data === "string") throw new Error("text record");
				for (const frame of Frame.decodeRecord(data)) {
					if (frame.type !== "stream") continue;
					if (frame.data[0] === 42) {
						ws.send(
							Frame.encode(
								{ type: "application_close", code: VarInt.from(0), reason: "received" },
								"qmux-02",
							),
						);
					} else received += frame.data.byteLength;
				}
			},
		},
	});
	onTestFinished(() => {
		server.stop(true);
	});
	const browser = await chromium.launch({
		channel: "chromium",
		headless: true,
		ignoreDefaultArgs: [
			"--disable-background-timer-throttling",
			"--disable-renderer-backgrounding",
			"--disable-backgrounding-occluded-windows",
		],
		args: ["--enable-automation", "--remote-debugging-port=0"],
	});
	try {
		// Playwright emulates focus even in background tabs. Attach to the default
		// context without emulation, using Chromium's own ephemeral debugging port.
		const cdp = await browser.newBrowserCDPSession();
		const { arguments: args } = await cdp.send("Browser.getBrowserCommandLine");
		const dir = args.find((arg) => arg.startsWith("--user-data-dir="))?.slice("--user-data-dir=".length);
		const [port] = (await Bun.file(`${dir}/DevToolsActivePort`).text()).split("\n");
		const connection = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { noDefaults: true });
		const context = connection.contexts()[0];
		const page = await context.newPage();
		await page.goto(origin);
		await (await context.newPage()).bringToFront();
		expect(await page.evaluate(() => document.visibilityState)).toBe("hidden");
		// Align to the first timer tick, then measure the next full background interval.
		const control = await page.evaluate(async () => {
			const tick = () => new Promise((resolve) => setTimeout(resolve, 10));
			await tick();
			const start = performance.now();
			await tick();
			return performance.now() - start;
		});
		expect(control).toBeGreaterThan(500);
		const result = await page.evaluate(
			async (url) => (await import(`${location.origin}/main.ts`)).burst(url),
			`ws://127.0.0.1:${server.port}/`,
		);
		expect(result.visibility).toBe("hidden");
		expect(result.peak).toBeGreaterThan(64 * 1024);
		expect(received).toBe(300_000);
		expect(result.elapsed).toBeLessThan(control / 2);
		await connection.close();
	} finally {
		await browser.close();
	}
}, 30_000);
