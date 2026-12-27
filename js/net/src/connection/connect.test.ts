import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration, Instant, sleep, yieldNow } from "@moq/clock";
import { hostTime, Manual } from "@moq/clock/test";
import { ConnectTimeout, SessionCode, SessionError } from "../error.ts";
import * as Ietf from "../ietf/index.ts";
import { Versions } from "../index.ts";
import { ClientSetup, ServerSetup } from "../lite/compat.ts";
import { ALPN, ALPN_05, ALPN_06, ALPN_07, Version as Lite } from "../lite/version.ts";
import { createMockTransportPair, manual } from "../mock.ts";
import { Stream } from "../stream.ts";
import { accept } from "./accept.ts";
import { type ConnectProps, carried, connect as connectSession, reachable } from "./connect.ts";
import { VERSIONS } from "./handshake.ts";

const url = new URL("https://example.com/test");

type Options = Omit<ConnectProps, "url">;
// The options of a dial, which takes no supplied transport.
type DialOptions = Omit<Options, "transport">;

function connect(url: URL, props: Options = {}) {
	return connectSession({ url, ...props });
}

// A relay URL as the token flow hands it to us.
const SECRET = "super-secret-jwt";
const authUrl = new URL(`https://example.com/test?jwt=${SECRET}#frag`);

async function settle() {
	await yieldNow();
}

const CONSOLE_METHODS = ["debug", "info", "log", "warn", "error"] as const;

// Collect everything connect writes to the console, joined per call.
function captureConsole(): { lines: string[]; restore: () => void } {
	const lines: string[] = [];
	const original = CONSOLE_METHODS.map((method) => [method, console[method]] as const);

	for (const method of CONSOLE_METHODS) {
		console[method] = (...args: unknown[]) => {
			lines.push(args.map((arg) => String(arg)).join(" "));
		};
	}

	return {
		lines,
		restore: () => {
			for (const [method, fn] of original) console[method] = fn;
		},
	};
}

const realTransport = globalThis.WebTransport;

// Stub `new WebTransport(...)` until the test finishes.
function stubTransport(stub: unknown) {
	globalThis.WebTransport = stub as typeof WebTransport;
	onTestFinished(() => (globalThis.WebTransport = realTransport));
}

// Hand connect() a mock transport through the normal `new WebTransport(...)` path, so
// the connect diagnostics run instead of being skipped by the `transport` option.
function stubWebTransport(transport: WebTransport) {
	// Biome forbids returning a value from a class constructor.
	stubTransport(function StubWebTransport(this: unknown) {
		return transport;
	});
}

// Connect through a stubbed `new WebTransport(...)`, returning the offered protocols and
// the negotiated version.
async function offered(alpn: string, props: DialOptions = {}) {
	const pair = createMockTransportPair(alpn);
	let protocols: string[] | undefined;

	function StubWebTransport(this: unknown, _url: string | URL, options: WebTransportOptions) {
		protocols = options.protocols;
		return pair.client;
	}
	stubTransport(StubWebTransport);

	const connection = await connect(url, { websocket: { enabled: false }, ...props });
	connection.abort();
	return { protocols, version: connection.version };
}

test("WebTransport offers lite-07 first by default, falling back to lite-06", async () => {
	onTestFinished(new Manual().install().close);
	const { protocols, version } = await offered(ALPN_07);
	expect(protocols?.slice(0, 2)).toEqual(["moq-lite-07", "moq-lite-06"]);
	expect(version).toBe("moq-lite-07");
	// The draft-23 port is partial, so it is offered only when named.
	expect(protocols).not.toContain(Ietf.ALPN.DRAFT_23);
	expect(protocols).toContain(Ietf.ALPN.DRAFT_22);
});

test("a default offer negotiates lite-06 with an older server", async () => {
	onTestFinished(new Manual().install().close);
	const { version } = await offered(ALPN_06);
	expect(version).toBe("moq-lite-06");
});

test("the wip lite-07 identifier is refused", async () => {
	await expect(offered(ALPN_07, { versions: ["moq-lite-07-wip"] })).rejects.toThrow(
		"unsupported version: moq-lite-07-wip",
	);
});

test("a raw QUIC URL dials WebTransport over https", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair(ALPN_06);
	let dialed: string | undefined;

	function StubWebTransport(this: unknown, target: string | URL) {
		dialed = target.toString();
		return pair.client;
	}
	stubTransport(StubWebTransport);

	const connection = await connect(new URL("moqt://example.com:4443/anon?jwt=x"), {
		websocket: { enabled: false },
	});
	connection.abort();

	expect(dialed).toBe("https://example.com:4443/anon?jwt=x");
});

// Serve `/certificate.sha256` from `respond`.
function fingerprintServer(respond: (request: Request) => Response | Promise<Response>) {
	let requests = 0;
	// A literal address skips getaddrinfo, which blocks this thread for up to 5 s when the host's nscd stalls.
	const server = Bun.serve({
		hostname: "127.0.0.1",
		port: 0,
		fetch(request) {
			requests++;
			return respond(request);
		},
	});
	return {
		url: new URL(`http://127.0.0.1:${server.port}/anon`),
		requests: () => requests,
		stop: () => server.stop(true),
	};
}

test("an http:// URL pins the fetched fingerprint and dials https", async () => {
	onTestFinished(new Manual().install().close);
	const fingerprint = "ab".repeat(32);
	const server = fingerprintServer(() => new Response(fingerprint));
	const pair = createMockTransportPair(ALPN_06);
	let dialed: string | undefined;
	let hashes: WebTransportHash[] | undefined;

	function StubWebTransport(this: unknown, target: string | URL, options: WebTransportOptions) {
		dialed = target.toString();
		hashes = options.serverCertificateHashes;
		return pair.client;
	}
	stubTransport(StubWebTransport);

	try {
		const connection = await connect(server.url, { websocket: { enabled: false } });
		connection.abort();
	} finally {
		server.stop();
	}

	expect(dialed).toBe(`https://127.0.0.1:${server.url.port}/anon`);
	expect(hashes?.map((hash) => [hash.algorithm, [...(hash.value as Uint8Array)]])).toEqual([
		["sha-256", Array(32).fill(0xab)],
	]);
});

test("a fingerprint fetch slower than the hedge starts no second dial", async () => {
	using clock = manual();
	// Hold the fingerprint until the clock has passed the 500 ms hedge: the hedge arms only once
	// the fingerprint resolves, so a slow fetch neither fires it nor fetches or dials twice.
	const requested = Promise.withResolvers<void>();
	const release = Promise.withResolvers<void>();
	const server = fingerprintServer(async () => {
		requested.resolve();
		await release.promise;
		return new Response("ab".repeat(32));
	});
	const pair = createMockTransportPair(ALPN_06);
	let dials = 0;
	function StubWebTransport(this: unknown) {
		dials++;
		return pair.client;
	}
	stubTransport(StubWebTransport);
	const captured = captureConsole();

	try {
		const connecting = connect(server.url, { websocket: { enabled: false } });
		await requested.promise;
		await clock.advance(Duration.millis(1_000));
		// The hedge logs inside its timer callback, so this catches it as deterministically as the
		// clock; the dial/request counts below race connect() cancelling the hedge once one dial wins.
		expect(captured.lines.filter((line) => line.includes("dialing a second"))).toEqual([]);
		release.resolve();
		const connection = await connecting;
		connection.abort();
	} finally {
		captured.restore();
		server.stop();
	}

	expect(dials).toBe(1);
	expect(server.requests()).toBe(1);
});

test("an http:// fingerprint longer than a SHA-256 is refused without reading the rest", async () => {
	onTestFinished(new Manual().install().close);
	// A chunked body with no Content-Length that never ends: only a bounded read can refuse it.
	const chunk = new TextEncoder().encode("a".repeat(1024));
	const server = fingerprintServer(
		() =>
			new Response(
				new ReadableStream({
					pull(controller) {
						controller.enqueue(chunk);
					},
				}),
			),
	);
	let dials = 0;
	function CountingWebTransport(this: unknown): never {
		dials++;
		throw new Error("unexpected dial");
	}
	stubTransport(CountingWebTransport);

	try {
		await expect(connect(server.url, { websocket: { enabled: false } })).rejects.toThrow(
			"fingerprint is longer than 64 hex characters",
		);
		expect(dials).toBe(0);
	} finally {
		server.stop();
	}
});

test("an http:// fingerprint of the wrong length or status is refused", async () => {
	onTestFinished(new Manual().install().close);
	stubTransport(function Unused(this: unknown): never {
		throw new Error("unexpected dial");
	});

	const short = fingerprintServer(() => new Response("ab".repeat(31)));
	const missing = fingerprintServer(() => new Response("no certificate\n", { status: 404 }));
	try {
		await expect(connect(short.url, { websocket: { enabled: false } })).rejects.toThrow(
			"fingerprint is 62 characters, expected 64 hex characters",
		);
		await expect(connect(missing.url, { websocket: { enabled: false } })).rejects.toThrow(
			"fingerprint fetch failed: HTTP 404",
		);
	} finally {
		short.stop();
		missing.stop();
	}
});

test("an http:// fingerprint redirect never reaches the portal", async () => {
	onTestFinished(new Manual().install().close);
	const portal = fingerprintServer(() => new Response("ab".repeat(32)));
	const server = fingerprintServer(() => Response.redirect(portal.url, 302));
	stubTransport(function Unused(this: unknown): never {
		throw new Error("unexpected dial");
	});
	try {
		await expect(connect(server.url, { websocket: { enabled: false } })).rejects.toThrow(
			"fingerprint fetch redirected (HTTP 302)",
		);
		expect(server.requests()).toBe(1);
		expect(portal.requests()).toBe(0);
	} finally {
		server.stop();
		portal.stop();
	}
});

test("a browser's opaque fingerprint redirect is refused without a visible HTTP status", async () => {
	onTestFinished(new Manual().install().close);
	stubTransport(function Unused(this: unknown): never {
		throw new Error("unexpected dial");
	});
	const redirect = Response.error();
	Object.defineProperty(redirect, "type", { value: "opaqueredirect" });
	const fetch = spyOn(globalThis, "fetch").mockResolvedValue(redirect);
	try {
		await expect(connect(new URL("http://relay.example/"), { websocket: { enabled: false } })).rejects.toThrow(
			"fingerprint fetch redirected, possible captive portal",
		);
	} finally {
		fetch.mockRestore();
	}
});

test("aborting connect aborts a pending http:// fingerprint fetch", async () => {
	hostTime(); // a real HTTP server
	const requested = Promise.withResolvers<void>();
	const aborted = Promise.withResolvers<void>();
	let aborts = 0;
	const server = fingerprintServer(async (request) => {
		request.signal.addEventListener(
			"abort",
			() => {
				aborts++;
				aborted.resolve();
			},
			{ once: true },
		);
		requested.resolve();
		// Keep the fetch pending until the client goes away.
		await aborted.promise;
		return new Response();
	});
	stubTransport(function Unused(this: unknown): never {
		throw new Error("unexpected dial");
	});

	const controller = new AbortController();
	const pending = connect(server.url, { websocket: { enabled: false }, signal: controller.signal });
	try {
		await Promise.race([requested.promise, pending]);
		expect(server.requests()).toBe(1);

		controller.abort(new Error("stop"));
		await expect(pending).rejects.toThrow("stop");
		await aborted.promise;
		expect(aborts).toBe(1);
	} finally {
		controller.abort();
		server.stop();
	}
});

test("a failed connect names why the transport failed", async () => {
	onTestFinished(new Manual().install().close);
	function FailingWebTransport(this: unknown): never {
		throw new Error("handshake refused");
	}
	stubTransport(FailingWebTransport);

	await expect(connect(url, { websocket: { enabled: false } })).rejects.toThrow("handshake refused");
});

test("connect logs the relay URL without its credentials", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair(ALPN_05);
	stubWebTransport(pair.client);
	const captured = captureConsole();

	try {
		const connection = await connect(authUrl, { websocket: { enabled: false } });
		connection.abort();
	} finally {
		captured.restore();
	}

	// The diagnostics must still identify the relay, just without the path or query.
	expect(captured.lines.length).toBeGreaterThan(0);
	expect(captured.lines.every((line) => line.includes("https://example.com:443"))).toBe(true);

	for (const line of captured.lines) {
		expect(line).not.toContain(SECRET);
		expect(line).not.toContain("jwt");
	}
});

test("already-aborted signal rejects without connecting", async () => {
	let connects = 0;

	class CountingWebTransport {
		ready = new Promise<void>(() => {});
		closed = new Promise<void>(() => {});

		constructor() {
			connects++;
		}

		close() {}
	}

	stubTransport(CountingWebTransport);

	const controller = new AbortController();
	controller.abort();

	const err = await connect(url, { signal: controller.signal, websocket: { enabled: false } }).then(
		() => undefined,
		(reason: unknown) => reason,
	);
	expect(err).toBeInstanceOf(DOMException);
	expect((err as DOMException).name).toBe("AbortError");
	expect(connects).toBe(0);
});

test("abort mid-connect rejects with the reason and closes the transport", async () => {
	onTestFinished(new Manual().install().close);
	let closes = 0;

	class PendingWebTransport {
		ready = new Promise<void>(() => {});
		closed = new Promise<void>(() => {});

		close() {
			closes++;
		}
	}

	stubTransport(PendingWebTransport);

	const controller = new AbortController();
	const reason = new Error("deadline");

	const result = connect(url, { signal: controller.signal, websocket: { enabled: false } }).then(
		() => undefined,
		(err: unknown) => err,
	);

	await settle();
	expect(closes).toBe(0);

	controller.abort(reason);
	expect(await result).toBe(reason);

	await settle();
	expect(closes).toBe(1);
});

test("abort after a successful connect does nothing", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair(ALPN_05);

	// Biome forbids returning a value from a class constructor.
	function StubWebTransport(this: unknown) {
		return pair.client;
	}
	stubTransport(StubWebTransport);

	let closed = false;
	void pair.client.closed.then(() => {
		closed = true;
	});

	const controller = new AbortController();
	const connection = await connect(url, { signal: controller.signal, websocket: { enabled: false } });

	controller.abort();
	await settle();
	expect(closed).toBe(false);

	connection.abort();
});

test("abort race never returns a closed connection", async () => {
	onTestFinished(new Manual().install().close);
	// Sweep the microtask window between winning the transport race and returning its connection.
	for (let hops = 0; hops < 12; hops++) {
		const pair = createMockTransportPair(ALPN_05);
		const controller = new AbortController();
		const reason = new Error(`abort after ${hops} microtasks`);

		let transportClosed = false;
		void pair.client.closed.then(() => {
			transportClosed = true;
		});

		const outcome = connect(url, { signal: controller.signal, transport: pair.client }).then(
			(connection) => ({ connection }),
			(err: unknown) => ({ err }),
		);

		void (async () => {
			for (let i = 0; i < hops; i++) await Promise.resolve();
			controller.abort(reason);
		})();

		const result = await outcome;
		await settle();

		if ("connection" in result) {
			expect(transportClosed).toBe(false);
			result.connection.abort();
		} else {
			expect(result.err).toBe(reason);
			expect(transportClosed).toBe(true);
		}
	}
});

test("connect without a signal still works", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair(ALPN_05);

	const connection = await connect(url, { transport: pair.client });
	expect(connection.url.href).toBe(url.href);

	connection.abort();
});

// A session-level stream failure promises an authoritative session close, even when the
// browser publishes that close after the reset-only fallback would otherwise fire.
test("SETUP preserves a delayed session close code", async () => {
	using clock = manual();
	const closed = Promise.withResolvers<WebTransportCloseInfo>();
	let localCloses = 0;
	const transport = {
		protocol: "",
		closed: closed.promise,
		createBidirectionalStream: async () => {
			throw Object.assign(new Error("session closing"), { source: "session", streamErrorCode: null });
		},
		close: () => {
			localCloses++;
			closed.resolve({ closeCode: 0, reason: "" });
		},
	} as unknown as WebTransport;
	const result = connect(url, { transport }).then(
		() => new Error("unexpected admission"),
		(cause: unknown) => cause,
	);
	try {
		await clock.advance(Duration.millis(1_000));
		expect(localCloses).toBe(0);
		closed.resolve({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
		const cause = await result;
		expect(cause).toBeInstanceOf(SessionError);
		expect((cause as SessionError).code).toBe(SessionCode.Unauthorized);
	} finally {
		closed.resolve({ closeCode: 0, reason: "test cleanup" });
		await result;
	}
});

test("version capabilities agree with moq-net across all drafts", () => {
	const all = Object.keys(VERSIONS);
	const transport = ["moq-transport-23", "moq-transport-22", "moq-transport-20", "moq-transport-18"];
	expect(Versions.supporting({ auth: true }, all)).toEqual(["moq-lite-07"]);
	expect(Versions.supporting({ identity: true }, all)).toEqual(["moq-lite-07"]);
	expect(Versions.supporting({ hidden: true }, all)).toEqual(["moq-lite-07"]);
	expect(Versions.supporting({ setupToken: true }, all)).toEqual(["moq-lite-07", ...transport]);
	expect(Versions.supporting({ requestPath: true }, all)).toEqual([
		"moq-lite-07",
		"moq-lite-06",
		"moq-lite-05",
		...transport,
	]);
});

test("a capability filter preserves preference and requires explicit opt-in", async () => {
	onTestFinished(new Manual().install().close);
	const versions = Versions.supporting({ setupToken: true });
	expect((await offered(ALPN_07, { versions })).protocols).toEqual([
		ALPN_07,
		Ietf.ALPN.DRAFT_22,
		Ietf.ALPN.DRAFT_20,
		Ietf.ALPN.DRAFT_18,
	]);
	const custom = ["moq-transport-18", "moq-lite-06", "moq-transport-23"];
	expect(Versions.supporting({ requestPath: true, setupToken: true }, custom)).toEqual([
		"moq-transport-18",
		"moq-transport-23",
	]);
	expect(Versions.supporting({ auth: true }, custom)).toEqual([]);
	expect(Versions.supporting({ auth: true, requestPath: true })).toEqual(["moq-lite-07"]);
	expect(Versions.supporting({ auth: undefined })).toEqual(Versions.supporting({}));
});

test("a capability filter rejects invalid input before narrowing the offer", () => {
	expect(() => Versions.supporting({ auth: true }, ["moq-lite-06", "moq-lite-06"])).toThrow(TypeError);
	expect(() => Versions.supporting({ auth: true }, ["unknown"])).toThrow(TypeError);
	// @ts-expect-error Unknown requirements must also fail for JavaScript callers.
	expect(() => Versions.supporting({ authh: true })).toThrow(TypeError);
	// @ts-expect-error Optional requirements should be omitted.
	expect(() => Versions.supporting({ auth: false })).toThrow(TypeError);
});

test("versions map to WebTransport ALPNs in order", async () => {
	onTestFinished(new Manual().install().close);
	const versions = ["moq-lite-07", "moq-lite-06", "moq-transport-22", "moq-lite-02", "moq-lite-01"];
	expect((await offered(ALPN_07, { versions })).protocols).toEqual([ALPN_07, ALPN_06, Ietf.ALPN.DRAFT_22, ALPN]);
});

test("versions reject empty, duplicate, unsupported and ALPN spellings", async () => {
	for (const versions of [
		[],
		["moq-lite-06", "moq-lite-06"],
		["moq-lite-99"],
		["moq-transport-14"],
		["moq-transport-17"],
		["toString"],
		[Ietf.ALPN.DRAFT_22],
	]) {
		expect(await connect(url, { versions }).catch((err: unknown) => err)).toBeInstanceOf(TypeError);
	}
});

test("the removed per-transport protocols fail loudly", async () => {
	for (const props of [{ webtransport: { protocols: [ALPN_06] } }, { websocket: { protocols: [ALPN_06] } }]) {
		await expect(connect(url, props as Options)).rejects.toThrow("protocols was removed");
	}
});

test("a supplied transport warns that it ignores the dial's transport options", async () => {
	onTestFinished(new Manual().install().close);
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	onTestFinished(() => warn.mockRestore());
	const pair = createMockTransportPair(ALPN_06);
	const [server, client] = await Promise.all([
		accept({ url, transport: pair.server }),
		connect(url, { transport: pair.client, websocket: { enabled: false } }),
	]);
	expect(warn).toHaveBeenCalledWith("webtransport and websocket options are ignored with a supplied transport");
	client.abort();
	server.abort();
});

test("a supplied transport refuses a spread credential or version list at runtime", async () => {
	const transport = {} as WebTransport;
	for (const extra of [{ urlAuth: true }, { versions: ["moq-lite-06"] }]) {
		const spread: { transport: WebTransport } = { transport, ...extra };
		await expect(connect(url, spread)).rejects.toThrow(TypeError);
	}
});

test("a supplied WebTransport, which can't probe its peer, has no liveness", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair(ALPN_06);
	const [server, client] = await Promise.all([
		accept({ url, transport: pair.server }),
		connect(url, { transport: pair.client }),
	]);
	expect(client.liveness).toBeUndefined();
	expect(server.liveness).toBeUndefined();
	client.abort();
	server.abort();
});

test("accept reads a qmux session's protocol once its liveness waits for its parameters", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair(ALPN_06);
	// The server side as a probing qmux session whose parameters have not arrived: no protocol yet.
	let ready = false;
	const params = Promise.withResolvers<void>();
	Object.defineProperty(pair.server, "protocol", { get: () => (ready ? ALPN_06 : "") });
	Object.defineProperty(pair.server, "ready", { value: params.promise });
	Object.assign(pair.server, {
		probes: true,
		stale: false,
		staleChanged: () => new Promise(() => {}),
	});
	const accepting = accept({ url, transport: pair.server });
	const connecting = connect(url, { transport: pair.client });
	await settle();
	ready = true;
	params.resolve();
	const [server, client] = await Promise.all([accepting, connecting]);
	expect(server.version).toBe(client.version);
	expect(server.liveness?.peek()).toBe("live");
	client.abort();
	server.abort();
});

test("a peer cannot select outside the explicit versions", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair(ALPN_05);
	stubWebTransport(pair.client);
	await expect(connect(url, { versions: ["moq-lite-06"], websocket: { enabled: false } })).rejects.toThrow(
		`server selected an unoffered protocol: ${ALPN_05}`,
	);
});

test("an IETF version name negotiates its ALPN", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_22);
	stubWebTransport(pair.client);
	const [client, server] = await Promise.all([
		connect(url, { versions: ["moq-transport-22"], websocket: { enabled: false } }),
		accept({ url, transport: pair.server }),
	]);
	expect(client.version).toBe("moq-transport-22");
	client.abort();
	server.abort();
});

// Firefox before 155 reports no subprotocol at all, so `protocol` is undefined rather than "".
for (const protocol of ["", undefined]) {
	test(`SETUP negotiates the named versions with a peer whose protocol is ${JSON.stringify(protocol)}`, async () => {
		onTestFinished(new Manual().install().close);
		for (const [versions, want] of [
			[["moq-lite-07", "moq-lite-06"], "moq-lite-07"],
			[["moq-lite-06", "moq-lite-02"], "moq-lite-06"],
			[["moq-lite-01", "moq-lite-06"], "moq-lite-01"],
			[["moq-lite-04"], "moq-lite-04"],
		] as const) {
			const pair = createMockTransportPair("");
			Object.defineProperty(pair.client, "protocol", { value: protocol });
			stubWebTransport(pair.client);
			const [client, server] = await Promise.all([
				connect(url, { versions, websocket: { enabled: false } }),
				accept({ url, transport: pair.server }),
			]);
			expect(client.version).toBe(want);
			expect(server.version).toBe(want);
			client.abort();
			server.abort();
		}
	});
}

test("SETUP refuses a version the client did not name", async () => {
	using clock = manual();
	const pair = createMockTransportPair("");
	stubWebTransport(pair.client);
	const connecting = connect(url, {
		versions: ["moq-lite-07", "moq-lite-06"],
		websocket: { enabled: false },
	});
	// Handled now, since the refusal can land while the write below yields.
	connecting.catch(() => {});
	const stream = await Stream.accept(pair.server, Lite.DRAFT_02);
	if (!stream) throw new Error("no SETUP stream");
	await ClientSetup.decode(stream.reader);
	await new ServerSetup(BigInt(Lite.DRAFT_05)).encode(stream.writer);
	// The refusal waits out the grace a peer's close code gets. Driven outside `expect`, as
	// `Manual.drive` asks.
	await clock.drive(connecting.catch(() => {}));
	await expect(connecting).rejects.toThrow("unsupported server version: 0xff0dad05");
});

// The largest varint: a version code no `number` holds, as a GREASE or experimental version may be.
const UNKNOWN_VERSION = 0x3fff_ffff_ffff_ffffn;

test("a server skips an unknown 62-bit version offered ahead of a supported one", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair("");
	const accepting = accept({ url, transport: pair.server });
	const stream = await Stream.open(pair.client, { version: Lite.DRAFT_02 });
	await new ClientSetup([UNKNOWN_VERSION, BigInt(Lite.DRAFT_02)]).encode(stream.writer);
	const server = await accepting;
	expect(server.version).toBe("moq-lite-02");
	expect((await ServerSetup.decode(stream.reader)).version).toBe(BigInt(Lite.DRAFT_02));
	server.abort();
});

test("a client refuses an unknown 62-bit version selected in the SETUP", async () => {
	using clock = manual();
	const pair = createMockTransportPair("");
	stubWebTransport(pair.client);
	const connecting = connect(url, { websocket: { enabled: false } });
	// Handled now, since the refusal can land while the write below yields.
	connecting.catch(() => {});
	const stream = await Stream.accept(pair.server, Lite.DRAFT_02);
	if (!stream) throw new Error("no SETUP stream");
	await ClientSetup.decode(stream.reader);
	await new ServerSetup(UNKNOWN_VERSION).encode(stream.writer);
	// The refusal waits out the grace a peer's close code gets.
	await clock.drive(connecting.catch(() => {}));
	await expect(connecting).rejects.toThrow("unsupported server version: 0x3fffffffffffffff");
});

test("a server pinned to a version the client did not offer refuses the SETUP", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair("");
	const accepting = accept({ url, transport: pair.server, versions: ["moq-lite-05"] });
	// Handled now, since the refusal can land while the write below yields.
	accepting.catch(() => {});
	const stream = await Stream.open(pair.client, { version: Lite.DRAFT_02 });
	await new ClientSetup([BigInt(Lite.DRAFT_07), BigInt(Lite.DRAFT_06)]).encode(stream.writer);
	await expect(accepting).rejects.toThrow("no common version found");
});

test("a peer without an ALPN is refused when no named version negotiates in SETUP", async () => {
	using clock = manual();
	const pair = createMockTransportPair("");
	stubWebTransport(pair.client);
	const connecting = connect(url, { versions: ["moq-transport-22"], websocket: { enabled: false } });
	// The refusal waits out the grace a peer's close code gets.
	await clock.drive(connecting.catch(() => {}));
	await expect(connecting).rejects.toThrow("no version negotiates in SETUP");
});

// moq-transport negotiates only through its own ALPN, so the `moql` SETUP refuses every supported draft.
const IETF_VERSIONS = Object.values(Ietf.Version).map((v) => [Ietf.versionName(v), v] as const);

test.each(IETF_VERSIONS)("a client refuses %s selected in the moql SETUP", async (_, version) => {
	using clock = manual();
	const pair = createMockTransportPair("");
	stubWebTransport(pair.client);
	const connecting = connect(url, { websocket: { enabled: false } });
	// Handled now, since the refusal can land while the write below yields.
	connecting.catch(() => {});
	const stream = await Stream.accept(pair.server, Lite.DRAFT_02);
	if (!stream) throw new Error("no SETUP stream");
	await ClientSetup.decode(stream.reader);
	await new ServerSetup(BigInt(version)).encode(stream.writer);
	// The refusal waits out the grace a peer's close code gets.
	await clock.drive(connecting.catch(() => {}));
	await expect(connecting).rejects.toThrow(`unsupported server version: 0x${version.toString(16)}`);
});

test.each(IETF_VERSIONS)("a server refuses a client offering only %s in the moql SETUP", async (_, version) => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair("");
	const accepting = accept({ url, transport: pair.server });
	// Handled now, since the refusal can land while the write below yields.
	accepting.catch(() => {});
	const stream = await Stream.open(pair.client, { version: Lite.DRAFT_02 });
	await new ClientSetup([BigInt(version)]).encode(stream.writer);
	await expect(accepting).rejects.toThrow(`no common version found; client offered: ${version.toString(16)}`);
});

// Dial the fallback over a stubbed native WebSocketStream until `observe` has what the test needs
// from the offered subprotocols or the bytes sent. The peer never answers, so the client stays in
// the QMux handshake.
async function observeDial<T>(
	props: DialOptions,
	observe: (protocols: string[], sent: ReadableStream<Uint8Array>) => T | Promise<T>,
): Promise<T> {
	stubTransport(undefined);
	const native = globalThis as { WebSocketStream?: unknown };
	const original = native.WebSocketStream;
	const observed = Promise.withResolvers<T>();
	native.WebSocketStream = function StubWebSocketStream(url: string, options?: { protocols?: string[] }) {
		const protocols = options?.protocols ?? [];
		const sent = new TransformStream<Uint8Array, Uint8Array>();
		observed.resolve(observe(protocols, sent.readable));
		return {
			url,
			opened: Promise.resolve({
				readable: new ReadableStream(),
				writable: sent.writable,
				protocol: protocols[0] ?? "",
				extensions: "",
			}),
			closed: new Promise(() => {}),
			close() {},
		};
	};
	const controller = new AbortController();
	const attempt = connect(new URL("https://observe-dial.example.com/"), { ...props, signal: controller.signal });
	try {
		const unexpected = attempt.then(() => {
			throw new Error("unexpected WebSocket connection");
		});
		return await Promise.race([observed.promise, unexpected]);
	} finally {
		controller.abort();
		(await attempt.catch(() => undefined))?.abort();
		native.WebSocketStream = original;
	}
}

// The WebSocket subprotocols one connect() attempt asks a server for.
function websocketOffer(props: DialOptions): Promise<string[]> {
	return observeDial(props, (protocols) => protocols);
}

test("the WebSocket fallback offers the same versions", async () => {
	onTestFinished(new Manual().install().close);
	const defaults = await websocketOffer({});
	expect(defaults.some((protocol) => protocol.endsWith(ALPN_06))).toBe(true);
	expect(defaults.some((protocol) => protocol.endsWith(ALPN_07))).toBe(true);
	expect(defaults.some((protocol) => protocol.endsWith(Ietf.ALPN.DRAFT_23))).toBe(false);

	// Include the opt-in drafts. No IETF ALPN pairs with qmux-00.
	const named = await websocketOffer({ versions: IETF_VERSIONS.map(([name]) => name) });
	expect(named.filter((protocol) => protocol.includes("."))).toEqual(
		Object.values(Ietf.ALPN).flatMap((alpn) => [`qmux-02.${alpn}`, `qmux-01.${alpn}`]),
	);

	const asked = await websocketOffer({ versions: ["moq-lite-07", "moq-lite-06"] });
	expect(asked.filter((protocol) => protocol.includes("."))).toEqual(
		[ALPN_07, ALPN_06].flatMap((alpn) => [`qmux-02.${alpn}`, `qmux-01.${alpn}`, `qmux-00.${alpn}`]),
	);
});

// Read wire parameters without making qmux's private codec part of net's TS project.
const { decodeRecord } = require("../../../qmux/src/frame.ts");

interface ReceiveLimits {
	initialMaxStreamsBidi: bigint;
	initialMaxStreamsUni: bigint;
	initialMaxData: bigint;
	initialMaxStreamDataBidiLocal: bigint;
	initialMaxStreamDataBidiRemote: bigint;
	initialMaxStreamDataUni: bigint;
	maxIdleTimeout: bigint;
}

// Read the WebSocket fallback's advertised receive limits from its first QMux record.
function websocketStreamLimits(props: DialOptions): Promise<ReceiveLimits> {
	return observeDial({ versions: ["moq-lite-06"], ...props }, async (_protocols, sent) => {
		const { value } = await sent.getReader().read();
		if (!value) throw new Error("no QMux record");
		for (const frame of decodeRecord(value)) {
			if (frame.type === "transport_parameters") return frame.params;
		}
		throw new Error("no transport parameters in the first QMux record");
	});
}

test("the WebSocket fallback grants stream limits and receive windows", async () => {
	onTestFinished(new Manual().install().close);
	const defaults = await websocketStreamLimits({});
	expect(defaults).toMatchObject({
		initialMaxStreamsBidi: 10_000n,
		initialMaxStreamsUni: 10_000n,
		initialMaxData: 4_194_304n,
		initialMaxStreamDataBidiLocal: 4_194_304n,
		initialMaxStreamDataBidiRemote: 4_194_304n,
		initialMaxStreamDataUni: 4_194_304n,
		maxIdleTimeout: 30_000n,
	});
	expect(
		await websocketStreamLimits({
			websocket: {
				maxStreams: 3,
				receiveWindow: 65_537,
				streamReceiveWindow: 16_385,
				idleTimeout: null,
			},
		}),
	).toMatchObject({
		initialMaxStreamsBidi: 3n,
		initialMaxStreamsUni: 3n,
		initialMaxData: 65_537n,
		initialMaxStreamDataBidiLocal: 16_385n,
		initialMaxStreamDataBidiRemote: 16_385n,
		initialMaxStreamDataUni: 16_385n,
		maxIdleTimeout: 0n,
	});
});

test("WebSocket limits must be positive safe integers", async () => {
	for (const key of ["maxStreams", "receiveWindow", "streamReceiveWindow"] as const) {
		for (const value of [0, -1, 1.5, Number.NaN, Infinity, Number.MAX_SAFE_INTEGER + 1]) {
			await expect(connect(url, { websocket: { [key]: value } })).rejects.toThrow(RangeError);
		}
	}
	await expect(connect(url, { websocket: { idleTimeout: Duration.ZERO } })).rejects.toThrow(RangeError);
});

// A WebTransport whose handshake nothing ever answers, as a dial to a dead target is.
function silentWebTransport(): { closes: () => number; restore: () => void } {
	const original = globalThis.WebTransport;
	let closes = 0;
	class SilentWebTransport {
		ready = new Promise<void>(() => {});
		closed = new Promise<void>(() => {});
		close() {
			closes++;
		}
	}
	globalThis.WebTransport = SilentWebTransport as unknown as typeof WebTransport;
	return { closes: () => closes, restore: () => (globalThis.WebTransport = original) };
}

// Record how a connect settles, without awaiting it.
function track(attempt: Promise<unknown>): { outcome: () => unknown } {
	let outcome: unknown;
	attempt.then(
		() => (outcome = "connected"),
		(err: unknown) => (outcome = err),
	);
	return { outcome: () => outcome };
}

test("a dial nothing answers fails with ConnectTimeout after the default timeout and closes the transport", async () => {
	using clock = manual();
	const silent = silentWebTransport();
	try {
		const attempt = track(connect(url, { websocket: { enabled: false } }));
		await clock.advance(Duration.millis(29_999));
		expect(attempt.outcome()).toBeUndefined();

		await clock.advance(Duration.millis(1));
		await settle();
		expect(attempt.outcome()).toBeInstanceOf(ConnectTimeout);
		expect((attempt.outcome() as ConnectTimeout).timeout).toEqual(Duration.millis(30_000));
		// The dial and its hedge.
		expect(silent.closes()).toBe(2);
	} finally {
		silent.restore();
	}
});

test("a null timeout waits for the caller, and a zero one is refused", async () => {
	using clock = manual();
	const silent = silentWebTransport();
	try {
		const controller = new AbortController();
		const attempt = track(
			connect(url, { websocket: { enabled: false }, timeout: null, signal: controller.signal }),
		);
		await clock.advance(Duration.millis(600_000));
		expect(attempt.outcome()).toBeUndefined();

		const reason = new Error("teardown");
		controller.abort(reason);
		await settle();
		expect(attempt.outcome()).toBe(reason);
		await expect(connect(url, { timeout: Duration.ZERO })).rejects.toThrow(RangeError);
	} finally {
		silent.restore();
	}
});

test("the caller's abort wins over the timeout and disarms it", async () => {
	using clock = manual();
	const silent = silentWebTransport();
	try {
		const controller = new AbortController();
		const attempt = track(connect(url, { websocket: { enabled: false }, signal: controller.signal }));
		await clock.advance(Duration.millis(10_000));
		const reason = new Error("teardown");
		controller.abort(reason);
		await settle();
		expect(attempt.outcome()).toBe(reason);

		await clock.advance(Duration.millis(60_000));
		expect(attempt.outcome()).toBe(reason);
		// The dial and its hedge.
		expect(silent.closes()).toBe(2);
	} finally {
		silent.restore();
	}
});

test("a handshake the peer never answers times out on a supplied transport too", async () => {
	using clock = manual();
	// The `moql` ALPN negotiates in SETUP, which nothing on the other side answers.
	const pair = createMockTransportPair(ALPN);
	let transportClosed = false;
	void pair.client.closed.then(
		() => (transportClosed = true),
		() => (transportClosed = true),
	);

	const attempt = track(connect(url, { transport: pair.client, timeout: Duration.millis(5_000) }));
	await clock.advance(Duration.millis(4_999));
	expect(attempt.outcome()).toBeUndefined();

	await clock.advance(Duration.millis(1));
	await settle();
	expect(attempt.outcome()).toBeInstanceOf(ConnectTimeout);
	expect(transportClosed).toBe(true);
});

type Dial = "hang" | "ok" | { failAfter: Duration } | { openWhen: Promise<void> };

// Stub WebTransport so each dial behaves as `plan` says, recording when it was dialed (on
// the Manual clock) and how often it was closed.
function webTransportPlan(clock: Manual, plan: (dial: number) => Dial) {
	const original = globalThis.WebTransport;
	const dials: { at: number; closes: number }[] = [];
	globalThis.WebTransport = function StubWebTransport() {
		const index = dials.length;
		const record = { at: clock.now().since(Instant.ZERO).asMillis(), closes: 0 };
		dials.push(record);
		const dial = plan(index);
		if (dial === "hang" || (typeof dial === "object" && "failAfter" in dial)) {
			const ready =
				dial === "hang"
					? new Promise<void>(() => {})
					: sleep(dial.failAfter).then(() => {
							throw new Error(`refused ${index}`);
						});
			ready.catch(() => {});
			return {
				ready,
				closed: new Promise<void>(() => {}),
				close() {
					record.closes++;
				},
			};
		}
		const pair = createMockTransportPair(ALPN_06);
		const close = pair.client.close.bind(pair.client);
		pair.client.close = (info?: WebTransportCloseInfo) => {
			record.closes++;
			close(info);
		};
		if (dial !== "ok") Object.defineProperty(pair.client, "ready", { value: dial.openWhen.then(() => undefined) });
		return pair.client;
	} as unknown as typeof WebTransport;
	return { dials, restore: () => (globalThis.WebTransport = original) };
}

test("a dial still unopened after 500 ms is hedged, and the hedge wins when the first hangs", async () => {
	using clock = manual();
	const plan = webTransportPlan(clock, (dial) => (dial === 0 ? "hang" : "ok"));
	try {
		const attempt = connect(url, { websocket: { enabled: false } });
		await clock.advance(Duration.millis(499));
		expect(plan.dials.length).toBe(1);

		await clock.advance(Duration.millis(1));
		const connection = await attempt;
		expect(plan.dials.map((dial) => dial.at)).toEqual([0, 500]);
		await settle();
		expect(plan.dials.map((dial) => dial.closes)).toEqual([1, 0]);
		connection.abort();
	} finally {
		plan.restore();
	}
});

test("a dial that opens within 500 ms is not hedged", async () => {
	using clock = manual();
	const plan = webTransportPlan(clock, () => "ok");
	try {
		const connection = await connect(url, { websocket: { enabled: false } });
		await clock.advance(Duration.millis(5_000));
		expect(plan.dials.length).toBe(1);
		connection.abort();
	} finally {
		plan.restore();
	}
});

test("a dial that fails outright is not hedged", async () => {
	using clock = manual();
	const plan = webTransportPlan(clock, () => ({ failAfter: Duration.millis(100) }));
	try {
		const attempt = track(connect(url, { websocket: { enabled: false } }));
		await clock.advance(Duration.millis(5_000));
		await settle();
		expect(plan.dials.length).toBe(1);
		expect((attempt.outcome() as Error).message).toBe("no transport connected: refused 0");
	} finally {
		plan.restore();
	}
});

test("when a dial and its hedge both fail, the first dial's reason is reported", async () => {
	using clock = manual();
	// The hedge dials at 500 ms and fails at 600 ms; the first fails at 1.5 s.
	const plan = webTransportPlan(clock, (dial) => ({ failAfter: Duration.millis(dial === 0 ? 1_500 : 100) }));
	try {
		const attempt = track(connect(url, { websocket: { enabled: false } }));
		await clock.advance(Duration.millis(2_000));
		await settle();
		expect(plan.dials.length).toBe(2);
		expect((attempt.outcome() as Error).message).toBe("no transport connected: refused 0");
	} finally {
		plan.restore();
	}
});

test("when a dial and its hedge open in the same turn, one wins and the other is closed", async () => {
	using clock = manual();
	let open: () => void = () => {};
	const opened = new Promise<void>((resolve) => (open = resolve));
	// The first opens the moment the hedge dials, and the hedge opens at once.
	const plan = webTransportPlan(clock, (dial) => {
		if (dial === 0) return { openWhen: opened };
		open();
		return "ok";
	});
	try {
		const attempt = connect(url, { websocket: { enabled: false } });
		await clock.advance(Duration.millis(500));
		const connection = await attempt;
		await settle();
		expect(plan.dials.length).toBe(2);
		expect(plan.dials.map((dial) => dial.closes).sort()).toEqual([0, 1]);
		connection.abort();
	} finally {
		plan.restore();
	}
});

test("a hedge that opens after the first dial failed still wins", async () => {
	using clock = manual();
	// The hedge dials at 500 ms and opens at 2 s; the first fails at 1.5 s in between.
	const plan = webTransportPlan(clock, (dial) =>
		dial === 0 ? { failAfter: Duration.millis(1_500) } : { openWhen: sleep(Duration.millis(1_500)) },
	);
	try {
		const attempt = connect(url, { websocket: { enabled: false } });
		await clock.advance(Duration.millis(2_000));
		const connection = await attempt;
		expect(plan.dials.map((dial) => dial.at)).toEqual([0, 500]);
		connection.abort();
	} finally {
		plan.restore();
	}
});

function stubBrowserGlobals() {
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

test("a hidden WebTransport dial defers its hedge until the page becomes visible", async () => {
	using clock = manual();
	const browser = stubBrowserGlobals();
	browser.doc.hidden = true;
	const plan = webTransportPlan(clock, (dial) => (dial === 0 ? "hang" : "ok"));
	try {
		const attempt = connect(url, { websocket: { enabled: false } });
		await clock.advance(Duration.millis(2_000));
		expect(plan.dials.map((dial) => dial.at)).toEqual([0]);

		browser.doc.hidden = false;
		browser.doc.dispatchEvent(new Event("visibilitychange"));
		const connection = await attempt;
		await settle();
		expect(plan.dials.map((dial) => dial.at)).toEqual([0, 2_000]);
		expect(plan.dials.map((dial) => dial.closes)).toEqual([1, 0]);
		connection.abort();
	} finally {
		plan.restore();
	}
});

test("a dial that hides before the hedge timer defers its hedge until visible again", async () => {
	using clock = manual();
	const browser = stubBrowserGlobals();
	const plan = webTransportPlan(clock, (dial) => (dial === 0 ? "hang" : "ok"));
	try {
		const attempt = connect(url, { websocket: { enabled: false } });
		await clock.advance(Duration.millis(400));
		expect(plan.dials.length).toBe(1);

		browser.doc.hidden = true;
		await clock.advance(Duration.millis(1_000));
		expect(plan.dials.map((dial) => dial.at)).toEqual([0]);

		browser.doc.hidden = false;
		browser.doc.dispatchEvent(new Event("visibilitychange"));
		const connection = await attempt;
		await settle();
		expect(plan.dials.map((dial) => dial.at)).toEqual([0, 1_400]);
		expect(plan.dials.map((dial) => dial.closes)).toEqual([1, 0]);
		connection.abort();
	} finally {
		plan.restore();
	}
});

test("an offline WebTransport dial defers its hedge until online and visible", async () => {
	using clock = manual();
	const browser = stubBrowserGlobals();
	browser.doc.hidden = true;
	browser.nav.onLine = false;
	const plan = webTransportPlan(clock, (dial) => (dial === 0 ? "hang" : "ok"));
	try {
		const attempt = connect(url, { websocket: { enabled: false } });
		await clock.advance(Duration.millis(2_000));
		expect(plan.dials.map((dial) => dial.at)).toEqual([0]);

		// Becoming visible while still offline keeps the hedge deferred.
		browser.doc.hidden = false;
		browser.doc.dispatchEvent(new Event("visibilitychange"));
		await settle();
		expect(plan.dials.length).toBe(1);

		// Coming online while visible starts the hedge immediately.
		browser.nav.onLine = true;
		browser.win.dispatchEvent(new Event("online"));
		const connection = await attempt;
		await settle();
		expect(plan.dials.map((dial) => dial.at)).toEqual([0, 2_000]);
		expect(plan.dials.map((dial) => dial.closes)).toEqual([1, 0]);
		connection.abort();
	} finally {
		plan.restore();
	}
});

test("a deferred hedge removes its listeners when the first dial settles or is cancelled", async () => {
	using clock = manual();
	const browser = stubBrowserGlobals();
	const signals: AbortSignal[] = [];
	for (const target of [browser.doc, browser.win]) {
		const add = target.addEventListener.bind(target);
		target.addEventListener = ((
			type: string,
			listener: EventListenerOrEventListenerObject,
			options?: boolean | AddEventListenerOptions,
		) => {
			if (typeof options === "object" && options?.signal) signals.push(options.signal);
			add(type, listener, options);
		}) as typeof target.addEventListener;
	}

	// Subcase 1: first dial opens while hidden; listeners are cleaned up and no second dial starts.
	browser.doc.hidden = true;
	const opened = Promise.withResolvers<void>();
	let plan = webTransportPlan(clock, () => ({ openWhen: opened.promise }));
	try {
		const attempt = connect(url, { websocket: { enabled: false } });
		await clock.advance(Duration.millis(1_000));
		expect(plan.dials.length).toBe(1);
		expect(signals.length).toBe(2);
		expect(signals.every((s) => !s.aborted)).toBe(true);

		opened.resolve();
		const connection = await attempt;
		expect(signals.every((s) => s.aborted)).toBe(true);
		expect(plan.dials.length).toBe(1);
		connection.abort();
	} finally {
		plan.restore();
	}

	// Subcase 2: caller aborts while hidden; listeners are cleaned up and later visibility does not dial.
	signals.length = 0;
	plan = webTransportPlan(clock, () => "hang");
	const controller = new AbortController();
	try {
		const attempt = track(connect(url, { websocket: { enabled: false }, signal: controller.signal }));
		await clock.advance(Duration.millis(1_000));
		expect(plan.dials.length).toBe(1);
		expect(signals.length).toBe(2);
		expect(signals.every((s) => !s.aborted)).toBe(true);

		controller.abort();
		await settle();
		expect(attempt.outcome()).toBeDefined();
		expect(signals.every((s) => s.aborted)).toBe(true);

		browser.doc.hidden = false;
		browser.doc.dispatchEvent(new Event("visibilitychange"));
		await settle();
		expect(plan.dials.length).toBe(1);
		expect(plan.dials.map((dial) => dial.closes)).toEqual([1]);
	} finally {
		plan.restore();
	}
});

test("when the WebSocket wins, every WebTransport dial is closed", async () => {
	using clock = manual();
	const plan = webTransportPlan(clock, () => "hang");
	// The WebSocket dials after 200 ms and opens after the hedge starts.
	const native = globalThis as { WebSocketStream?: unknown };
	const originalStream = native.WebSocketStream;
	native.WebSocketStream = class {
		url: string;
		opened = sleep(Duration.millis(400)).then(qmuxStreams);
		closed = new Promise(() => {});
		constructor(url: string) {
			this.url = url;
		}
		close() {}
	};
	const controller = new AbortController();
	try {
		// Its own host: a WebSocket win drops WebTransport's head start for that host and port afterwards.
		const pending = connect(new URL("https://websocket-wins.example.com/"), { signal: controller.signal });
		await clock.advance(Duration.millis(700));
		expect(plan.dials.map((dial) => dial.at)).toEqual([0, 500]);
		expect(plan.dials.map((dial) => dial.closes)).toEqual([1, 1]);

		// The WebSocket's SETUP is never answered.
		controller.abort();
		await pending.catch(() => undefined);
		await clock.advance(Duration.ZERO);
	} finally {
		native.WebSocketStream = originalStream;
		plan.restore();
	}
});

test("when WebTransport and WebSocket open in the same turn, the one not chosen is closed", async () => {
	using clock = manual();
	let open: () => void = () => {};
	const opened = new Promise<void>((resolve) => (open = resolve));
	const plan = webTransportPlan(clock, () => ({ openWhen: opened }));
	// A native-shaped WebSocketStream that opens on the same signal.
	let websocketCloses = 0;
	const native = globalThis as { WebSocketStream?: unknown };
	const originalStream = native.WebSocketStream;
	native.WebSocketStream = class {
		url: string;
		opened = opened.then(qmuxStreams);
		closed = new Promise(() => {});
		constructor(url: string) {
			this.url = url;
		}
		close() {
			websocketCloses++;
		}
	};
	const controller = new AbortController();
	try {
		// Its own host: a WebSocket win drops WebTransport's head start for that host and port afterwards.
		const pending = connect(new URL("https://same-turn.example.com/"), {
			websocket: { delay: Duration.millis(0) },
			signal: controller.signal,
		});
		await settle();
		open();
		await settle();
		await settle();
		// Exactly one transport lost the race, and it was closed.
		expect(plan.dials[0].closes + websocketCloses).toBe(1);

		// A WebSocket winner is still in SETUP, which nothing answers; a WebTransport one connected.
		controller.abort();
		const connection = await pending.catch(() => undefined);
		connection?.abort();
		await clock.advance(Duration.ZERO);
	} finally {
		native.WebSocketStream = originalStream;
		plan.restore();
	}
});

test("the caller's abort wins over a timeout that fires in the same turn", async () => {
	using clock = manual();
	const silent = silentWebTransport();
	try {
		const controller = new AbortController();
		const attempt = track(connect(url, { websocket: { enabled: false }, signal: controller.signal }));
		await settle();
		const reason = new Error("teardown");
		// Fire the timeout without running any task, then abort before one runs.
		clock.jump(Duration.millis(30_000));
		controller.abort(reason);
		await settle();
		expect(attempt.outcome()).toBe(reason);
	} finally {
		silent.restore();
	}
});

test("a connected session outlives its connect timeout", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN_06);
	let closed = false;
	void pair.client.closed.then(() => (closed = true));
	const connection = await connect(url, { transport: pair.client, timeout: Duration.millis(1_000) });
	await clock.advance(Duration.millis(2_000));
	await settle();
	expect(closed).toBe(false);
	connection.abort();
});

test("timeout race never returns a closed connection", async () => {
	// Sweep the microtask window between winning the transport race and returning its
	// connection, as "abort race never returns a closed connection" does for the signal.
	for (let hops = 0; hops < 12; hops++) {
		using clock = manual();
		const pair = createMockTransportPair(ALPN_05);
		let transportClosed = false;
		void pair.client.closed.then(() => {
			transportClosed = true;
		});
		const outcome = connect(url, { transport: pair.client, timeout: Duration.millis(1) }).then(
			(connection) => ({ connection }),
			(err: unknown) => ({ err }),
		);
		void (async () => {
			for (let i = 0; i < hops; i++) await Promise.resolve();
			clock.jump(Duration.millis(1));
		})();
		const result = await outcome;
		await settle();
		if ("connection" in result) {
			expect(transportClosed, `hops ${hops}`).toBe(false);
			result.connection.abort();
		} else {
			expect(result.err, `hops ${hops}`).toBeInstanceOf(ConnectTimeout);
			expect(transportClosed, `hops ${hops}`).toBe(true);
		}
	}
});

/** An opened WebSocketStream whose QMux server sent only its TRANSPORT_PARAMETERS (all
 *  defaults), which a session's `ready` waits for. */
function qmuxStreams() {
	return {
		readable: new ReadableStream({
			start: (controller) =>
				controller.enqueue(new Uint8Array([0xff, 0x51, 0x53, 0x30, 0x0d, 0x0a, 0x0d, 0x0a, 0])),
		}),
		writable: new WritableStream(),
		protocol: "qmux-01",
		extensions: "",
	};
}

type WebSocketDial = "hang" | "open" | { failAfter: Duration } | { openAfter: Duration };

// Their own host: a WebSocket that wins drops WebTransport's head start for its host and port afterwards.
const websocketUrl = new URL("https://websocket-only.example.com/");

// Stub a native WebSocketStream so each dial behaves as `plan` says, recording when it was
// dialed (on the Manual clock) and how often it was closed. WebTransport is removed, as in
// Safari, so the WebSocket is the only transport and dials at once.
function webSocketPlan(clock: Manual, plan: (dial: number) => WebSocketDial) {
	const native = globalThis as { WebSocketStream?: unknown; WebTransport?: unknown };
	const originalStream = native.WebSocketStream;
	const originalTransport = native.WebTransport;
	native.WebTransport = undefined;
	const dials: { at: number; closes: number }[] = [];
	const streams = qmuxStreams;
	native.WebSocketStream = class {
		url: string;
		opened: Promise<unknown>;
		closed = new Promise(() => {});
		#record: { at: number; closes: number };
		constructor(url: string) {
			this.url = url;
			const index = dials.length;
			this.#record = { at: clock.now().since(Instant.ZERO).asMillis(), closes: 0 };
			dials.push(this.#record);
			const dial = plan(index);
			if (dial === "hang") this.opened = new Promise(() => {});
			else if (dial === "open") this.opened = Promise.resolve(streams());
			else if ("failAfter" in dial)
				this.opened = sleep(dial.failAfter).then(() => {
					throw new Error(`refused ${index}`);
				});
			else this.opened = sleep(dial.openAfter).then(streams);
			this.opened.catch(() => {});
		}
		close() {
			this.#record.closes++;
		}
	};
	return {
		dials,
		restore: () => {
			native.WebSocketStream = originalStream;
			native.WebTransport = originalTransport;
		},
	};
}

test("a WebSocket dial still unopened after 2 s is closed and dialed again", async () => {
	using clock = manual();
	const plan = webSocketPlan(clock, (dial) => (dial === 0 ? "hang" : "open"));
	const controller = new AbortController();
	try {
		const pending = connect(websocketUrl, { signal: controller.signal });
		await clock.advance(Duration.millis(1_999));
		expect(plan.dials.length).toBe(1);

		await clock.advance(Duration.millis(1));
		expect(plan.dials.map((dial) => dial.at)).toEqual([0, 2_000]);
		// The session flushes its close for 100 ms before closing the socket.
		await clock.advance(Duration.millis(100));
		expect(plan.dials.map((dial) => dial.closes)).toEqual([1, 0]);

		// The second dial opened; its SETUP is never answered.
		controller.abort();
		await pending.catch(() => undefined);
		await clock.advance(Duration.ZERO);
	} finally {
		plan.restore();
	}
});

test("each WebSocket redial within an attempt waits twice as long", async () => {
	using clock = manual();
	const plan = webSocketPlan(clock, () => "hang");
	const controller = new AbortController();
	try {
		const pending = connect(websocketUrl, { timeout: null, signal: controller.signal });
		await clock.advance(Duration.millis(75_000));
		expect(plan.dials.map((dial) => dial.at)).toEqual([0, 2_000, 6_000, 14_000, 30_000, 60_000]);
		expect(plan.dials.map((dial) => dial.closes)).toEqual([1, 1, 1, 1, 1, 0]);

		controller.abort();
		await pending.catch(() => undefined);
	} finally {
		plan.restore();
	}
});

test("a WebSocket dial that fails outright is not redialed", async () => {
	using clock = manual();
	const plan = webSocketPlan(clock, () => ({ failAfter: Duration.millis(100) }));
	try {
		const attempt = track(connect(websocketUrl, {}));
		await clock.advance(Duration.millis(20_000));
		await settle();
		expect(plan.dials.length).toBe(1);
		expect((attempt.outcome() as Error).message).toBe("no transport connected: refused 0");
	} finally {
		plan.restore();
	}
});

test("a WebSocket dial that opens within 2 s is not redialed", async () => {
	using clock = manual();
	const plan = webSocketPlan(clock, () => ({ openAfter: Duration.millis(1_000) }));
	const controller = new AbortController();
	try {
		const pending = connect(websocketUrl, { signal: controller.signal });
		await clock.advance(Duration.millis(15_000));
		expect(plan.dials.length).toBe(1);

		controller.abort();
		await pending.catch(() => undefined);
		await clock.advance(Duration.ZERO);
	} finally {
		plan.restore();
	}
});

test("with the default timeout, a silent WebSocket is redialed and the attempt then times out", async () => {
	using clock = manual();
	const plan = webSocketPlan(clock, () => "hang");
	try {
		const attempt = track(connect(websocketUrl, {}));
		await clock.advance(Duration.millis(30_100));
		await settle();
		expect(attempt.outcome()).toBeInstanceOf(ConnectTimeout);
		expect(plan.dials.map((dial) => dial.at)).toEqual([0, 2_000, 6_000, 14_000]);
		expect(plan.dials.map((dial) => dial.closes)).toEqual([1, 1, 1, 1]);
	} finally {
		plan.restore();
	}
});

// One race on the Manual clock: WebTransport dials as `webtransport` says and the WebSocket as
// `websocket` says. Returns when each WebSocket dial started, relative to the connect.
async function raceOnce(
	clock: Manual,
	target: URL,
	webtransport: Dial,
	websocket: WebSocketDial,
	props: Options = {},
): Promise<number[]> {
	// `webSocketPlan` removes WebTransport; `webTransportPlan` puts a stub back over it.
	const sockets = webSocketPlan(clock, () => websocket);
	const transports = webTransportPlan(clock, () => webtransport);
	const start = clock.now().since(Instant.ZERO).asMillis();
	const controller = new AbortController();
	try {
		const pending = connect(target, { signal: controller.signal, ...props });
		await clock.advance(Duration.millis(600));
		// A WebSocket winner is still in SETUP, which nothing answers; a WebTransport one connected.
		controller.abort();
		const connection = await pending.catch(() => undefined);
		connection?.abort();
		await clock.advance(Duration.ZERO);
		return sockets.dials.map((dial) => dial.at - start);
	} finally {
		transports.restore();
		sockets.restore();
	}
}

// Each test below uses its own hosts, since the preference outlives the test.
for (const scheme of ["ws", "wss"]) {
	const target = new URL(`${scheme}://explicit-${scheme}.example.com:4443/anon`);

	test(`${scheme}:// dials immediately and leaves the next HTTPS race unchanged`, async () => {
		using clock = manual();
		// Load QMux before measuring the dial on the manual clock.
		await import("@moq/qmux");
		expect(await raceOnce(clock, target, "hang", "open")).toEqual([0]);
		const https = new URL(target);
		https.protocol = "https:";
		expect(await raceOnce(clock, https, "hang", "open")).toEqual([200]);
	});

	test(`${scheme}:// rejects disabled WebSocket and never probes WebTransport`, async () => {
		using clock = manual();
		const transports = webTransportPlan(clock, () => "ok");
		try {
			await expect(connect(target, { websocket: { enabled: false } })).rejects.toThrow(
				`WebSocket is disabled but required for ${scheme}:// URLs`,
			);
			expect(await reachable(target, {}, new AbortController().signal)).toBeUndefined();
			expect(transports.dials).toHaveLength(0);
		} finally {
			transports.restore();
		}
	});
}

test("a WebSocket win skips the head start for any path or query on that host and port", async () => {
	using clock = manual();
	const at = (path: string) => new URL(path, "https://preferred.example.com");
	expect(await raceOnce(clock, at("/a?jwt=one"), "hang", "open")).toEqual([200]);
	// Another path and a rotated token reach the same server.
	expect(await raceOnce(clock, at("/b?jwt=two"), "hang", "open")).toEqual([0]);
	expect(await raceOnce(clock, at("https://preferred.example.com:443/c"), "hang", "open")).toEqual([0]);
	// Another port is another server.
	expect(await raceOnce(clock, at("https://preferred.example.com:4443/a"), "hang", "open")).toEqual([200]);
});

test("the WebSocket preference is keyed by the server the fallback dials", async () => {
	using clock = manual();
	const websocket = { url: new URL("https://fallback.example.com/ws") };
	const primary = new URL("https://primary.example.com/");
	expect(await raceOnce(clock, primary, "hang", "open", { websocket })).toEqual([200]);
	// Another WebTransport server with the same fallback skips the head start.
	const secondary = new URL("https://secondary.example.com/");
	expect(await raceOnce(clock, secondary, "hang", "open", { websocket })).toEqual([0]);
	// Without the fallback URL, the WebSocket dials the primary, which never lost a race.
	expect(await raceOnce(clock, primary, "hang", "open")).toEqual([200]);
});

test("a WebSocket win expires five minutes after the race", async () => {
	using clock = manual();
	const target = new URL("https://expired.example.com/");
	expect(await raceOnce(clock, target, "hang", "open")).toEqual([200]);
	await clock.advance(Duration.secs(300));
	expect(await raceOnce(clock, target, "hang", "open")).toEqual([200]);
});

test("a WebTransport win restores the head start", async () => {
	using clock = manual();
	const target = new URL("https://recovered.example.com/");
	expect(await raceOnce(clock, target, "hang", "open")).toEqual([200]);
	// WebSocket won last, so it dials at once, but WebTransport opens first and wins.
	expect(await raceOnce(clock, target, { openWhen: sleep(Duration.millis(100)) }, "hang")).toEqual([0]);
	expect(await raceOnce(clock, target, "hang", "open")).toEqual([200]);
});

test("a moq-transport dial's requests carry SETUP's token, unless a Dials signer made it", () => {
	const text = (token?: Uint8Array) => token && new TextDecoder().decode(token);
	const setup = { url, setup: "jwt", connection: "jwt" };
	expect(text(carried(setup, false).token)).toBe("jwt");
	expect(carried(setup, false).pinned).toBe(false);
	// A signed proof is presented once, in SETUP, and a token change brings nothing either.
	expect(carried(setup, true)).toEqual({ pinned: true });
	// A URL's own credential rides the requests, and a token change leaves it.
	expect(carried({ url: authUrl, connection: SECRET }, false)).toEqual({
		token: new TextEncoder().encode(SECRET),
		pinned: true,
	});
});
