import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import type { Handle } from "../auth.ts";
import type { Pending } from "../auth_session.ts";
import * as Ietf from "../ietf/index.ts";
import * as Lite from "../lite/index.ts";
import { createMockTransportPair, manual } from "../mock.ts";
import { Reader } from "../stream.ts";
import { Connection } from "./pool.ts";
import type { Session } from "./session.ts";
import { credential, extra, fallback, Held, hold } from "./tokens.ts";

const URL_ = new URL("https://relay.example.com/room");
// Every offered version carries a SETUP token, or one does not and the URL carries it too.
const SETUP = { setupToken: true };
const URL_CARRIED = { setupToken: false };

test("versions with a SETUP token keep the credential out of the URL", () => {
	const dial = credential(URL_, ["a", "b"], SETUP);
	expect(dial.url.href).toBe(URL_.href);
	expect(dial.setup).toBe("a");
	expect(extra(dial, ["a", "b", "b"])).toEqual(["b"]);
});

test("an older offered version puts the credential in the URL too", () => {
	const dial = credential(new URL("https://relay.example.com/room?x=1"), ["a b"], URL_CARRIED);
	expect(dial.url.href).toBe("https://relay.example.com/room?x=1&jwt=a+b");
	expect(dial.setup).toBe("a b");
	expect(extra(dial, ["a b"])).toEqual([]);
});

test("a configured credential replaces a lone empty jwt", () => {
	for (const [url, expected] of [
		["https://relay.example.com/room?jwt=", "https://relay.example.com/room?jwt=a"],
		["https://relay.example.com/room?x=1&jwt=&y=2", "https://relay.example.com/room?x=1&y=2&jwt=a"],
		// Duplicates stay, so the service still refuses them.
		["https://relay.example.com/room?jwt=&jwt=", "https://relay.example.com/room?jwt=&jwt=&jwt=a"],
	] as const) {
		const dial = credential(new URL(url), ["a"], URL_CARRIED);
		expect(dial.url.href).toBe(expected);
		expect(dial.setup).toBe("a");
	}
	// A non-empty one anywhere is the URL's own credential, as Rust reads it.
	expect(credential(new URL("https://relay.example.com/room?jwt=&jwt=peer"), ["a"], URL_CARRIED).connection).toBe(
		"peer",
	);
	// The WebSocket fallback's own empty jwt gives way to the primary's credential too.
	const ws = fallback(
		new URL("https://relay.example.com/room?jwt=p"),
		new URL("wss://ws.example.com/room?jwt="),
		[],
		SETUP,
	);
	expect(ws.url.href).toBe("wss://ws.example.com/room?jwt=p");
});

test("a URL credential sends every other token on AUTH", () => {
	const url = new URL("https://relay.example.com/room?jwt=peer");
	const dial = credential(url, ["a", "peer"], URL_CARRIED);
	expect(dial.url.href).toBe(url.href);
	expect(dial.setup).toBeUndefined();
	expect(extra(dial, ["a", "peer"])).toEqual(["a"]);
});

test("a WebSocket fallback presents the credential its own URL decides", () => {
	const ws = new URL("wss://ws.example.com/room");
	// Its own `jwt` is its connection credential, so the configured token rides AUTH, not SETUP.
	const own = fallback(URL_, new URL("wss://ws.example.com/room?jwt=b"), ["a"], SETUP);
	expect(own.setup).toBeUndefined();
	expect(extra(own, ["a"])).toEqual(["a"]);
	// Without one it inherits the primary URL's, or else takes the configured tokens.
	expect(fallback(new URL("https://relay.example.com/room?jwt=p"), ws, ["a"], SETUP).url.href).toBe(
		`${ws.href}?jwt=p`,
	);
	const configured = fallback(URL_, ws, ["a"], URL_CARRIED);
	expect(configured.url.href).toBe(`${ws.href}?jwt=a`);
	expect(configured.setup).toBe("a");
});

test("the auth parameter carries the first token alone, in place of SETUP and jwt", () => {
	const carrier = { setupToken: false, urlAuth: true };
	const url = new URL("https://relay.example.com/room?x=1&auth=stale");
	const dial = credential(url, ["a b", "c"], carrier);
	// Replaced, not repeated, and never also in SETUP.
	expect(dial.url.href).toBe("https://relay.example.com/room?x=1&auth=a+b");
	expect(dial.setup).toBeUndefined();
	expect(dial.connection).toBe("a b");
	expect(extra(dial, ["a b", "c"])).toEqual(["c"]);
	// A replacement for it waits for the next dial: the relay takes no token of its own kind.
	expect(extra(dial, ["next", "c"])).toEqual(["c"]);
	// The configured URL is untouched, so a new credential for each dial changes no key.
	expect(url.searchParams.get("auth")).toBe("stale");

	// A URL's own jwt still decides, and the WebSocket fallback follows the same carrier.
	const peer = credential(new URL("https://relay.example.com/room?jwt=peer"), ["a"], carrier);
	expect(peer.url.searchParams.get("auth")).toBeNull();
	expect(peer.connection).toBe("peer");
	const ws = fallback(URL_, new URL("wss://ws.example.com/room"), ["a"], carrier);
	expect(ws.url.href).toBe("wss://ws.example.com/room?auth=a");
	expect(ws.setup).toBeUndefined();
});

test("with no token yet, the auth parameter still keeps a later first token off AUTH", () => {
	const dial = credential(URL_, [], { setupToken: false, urlAuth: true });
	expect(dial.url.href).toBe(URL_.href);
	expect(dial.setup).toBeUndefined();
	expect(extra(dial, ["later", "c"])).toEqual(["c"]);
});

test("no tokens present nothing", () => {
	const dial = credential(URL_, [], URL_CARRIED);
	expect(dial.url.href).toBe(URL_.href);
	expect(dial.setup).toBeUndefined();
});

/** A handle whose answers the test releases one token at a time. */
function handle() {
	const answers = new Map<string, () => void>();
	const closed: string[] = [];
	const presented: string[] = [];
	const fake = {
		present(token: string) {
			presented.push(token);
			const pending = {
				held: false,
				inband: true,
				answered: Promise.resolve(),
				closed: new Promise<never>(() => {}),
				close: () => closed.push(token),
			};
			pending.answered = new Promise<void>((resolve) =>
				answers.set(token, () => {
					pending.held = true;
					resolve();
				}),
			);
			return pending as unknown as Pending;
		},
	} as unknown as Handle;
	const answer = async (token: string) => {
		const resolve = answers.get(token);
		if (!resolve) throw new Error(`${token} was never presented`);
		resolve();
		// Let the answer and the settle it schedules run.
		for (let i = 0; i < 3; i++) await Promise.resolve();
	};
	return { fake, answers, closed, presented, answer };
}

test("a replaced token is withdrawn only once its replacement answers", async () => {
	const { fake, answers, closed, answer } = handle();
	const held = new Held(fake, credential(URL_, ["connection"], SETUP));
	held.update(["connection", "old"]);
	expect([...answers.keys()]).toEqual(["old"]);
	await answer("old");

	held.update(["connection", "new"]);
	expect([...answers.keys()]).toEqual(["old", "new"]);
	expect(closed).toEqual([]);

	await answer("new");
	expect(closed).toEqual(["old"]);
});

test("a token replaced before its answer is withdrawn at once", async () => {
	const { fake, closed, answer } = handle();
	const held = new Held(fake, credential(URL_, ["connection"], SETUP));
	held.update(["connection", "old"]);
	await answer("old");
	held.update(["connection", "first"]);
	held.update(["connection", "second"]);
	// The unanswered replacement adds nothing; the granted token waits for an answer.
	expect(closed).toEqual(["first"]);
	await answer("second");
	expect(closed).toEqual(["first", "old"]);
});

test("sessions sharing an auth handle present each configured token once", async () => {
	const { fake, closed, presented, answer } = handle();
	const first = { auth: fake } as unknown as Session;
	const second = { auth: fake } as unknown as Session;
	hold(first, credential(URL_, ["connection", "a"], SETUP), ["connection", "a"]);
	await answer("a");

	// A reconnect on the same handle, whose credential now comes from the URL.
	const url = new URL("https://relay.example.com/room?jwt=peer");
	hold(second, credential(url, ["connection", "a"], SETUP), ["connection", "a"]);
	expect(presented).toEqual(["a", "connection"]);
	expect(closed).toEqual([]);
});

const binary = { kind: 300n, value: new Uint8Array([0, 255, 128]) };

test("a binary SETUP token excludes other credentials before dialing", async () => {
	const jwt = new URL("?jwt=", URL_);
	// @ts-expect-error SETUP takes the place of the tokens list, even an empty one.
	await expect(Connection.connect({ url: URL_, setupToken: binary, tokens: [] })).rejects.toThrow(TypeError);
	for (const urlAuth of [true, false]) {
		// @ts-expect-error A binary credential cannot ride in the URL.
		await expect(Connection.connect({ url: URL_, setupToken: binary, urlAuth })).rejects.toThrow(TypeError);
	}
	for (const props of [{ url: jwt }, { websocket: { url: jwt } }]) {
		await expect(Connection.connect({ url: URL_, setupToken: binary, ...props })).rejects.toThrow(TypeError);
	}
});

for (const [protocol, kind] of [
	[Lite.ALPN_07, 300n],
	[Lite.ALPN_06, 0n],
] as const) {
	test(`a binary token of kind ${kind} fails on ${protocol}`, async () => {
		using clock = manual();
		const pair = createMockTransportPair(protocol);
		const connecting = Connection.connect({ url: URL_, transport: pair.client, setupToken: { ...binary, kind } });
		await clock.drive(connecting.catch(() => {}));
		await expect(connecting).rejects.toThrow(/SETUP token/);
	});
}

test("lite-07 carries the raw bytes of a kind-zero SETUP token", async () => {
	const installed = new Manual().install();
	const pair = createMockTransportPair(Lite.ALPN_07);
	const session = await Connection.connect({
		url: URL_,
		transport: pair.client,
		setupToken: { ...binary, kind: 0n },
	});
	onTestFinished(() => session.close());
	onTestFinished(installed.close);
	const next = await pair.server.incomingUnidirectionalStreams.getReader().read();
	if (next.done) throw new Error("no SETUP stream");
	const reader = new Reader(next.value, undefined, Lite.Version.DRAFT_07);
	expect(await reader.u53()).toBe(Lite.DataType.Setup);
	expect((await Lite.Setup.decode(reader, Lite.Version.DRAFT_07)).token).toEqual(binary.value);
});

for (const props of [{ tokens: ["credential"] }, { setupToken: binary }]) {
	test(`an IETF client presents ${Object.keys(props)} in SETUP`, async () => {
		onTestFinished(new Manual().install().close);
		const version = Ietf.Version.DRAFT_18;
		const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
		onTestFinished(() => pair.client.close());
		// Never answered: only the SETUP the client writes matters here.
		void Connection.connect({ url: URL_, transport: pair.client, ...props }).catch(() => {});

		const streams = pair.server.incomingUnidirectionalStreams.getReader();
		const next = await streams.read();
		if (next.done) throw new Error("no SETUP stream");
		const reader = new Reader(next.value, undefined, version);
		expect(await reader.u53()).toBe(Ietf.Setup.id);
		const setup = await Ietf.Setup.decode(reader, version);
		expect(Ietf.tokenFromSetup(setup.parameters)).toEqual(
			props.setupToken ?? {
				kind: Ietf.TOKEN_OUT_OF_BAND,
				value: new TextEncoder().encode("credential"),
			},
		);
	});
}
