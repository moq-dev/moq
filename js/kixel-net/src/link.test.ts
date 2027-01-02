import { beforeEach, describe, expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Claims } from "./claims.ts";
import { connect, over } from "./connect.ts";
import { CloseCode, LinkError, ResetCode } from "./error.ts";
import { concat } from "./io.ts";
import { ended, linked, NOTHING, type Relay, reset, settle, setup, varints } from "./relay.test-util.ts";
import type { Handler, Opened, Port, Service, ServiceId } from "./service.ts";
import { Switch } from "./stream.ts";
import {
	decodeAuthReply,
	decodeGoaway,
	encodeAuth,
	encodeAuthReply,
	encodeGoaway,
	encodeProbe,
	StreamType,
} from "./wire.ts";

let clock: Manual;
beforeEach(() => {
	clock = new Manual();
	clock.install();
});

const text = (text: string) => new TextEncoder().encode(text);

/** A service that keeps whatever reaches it. */
class Sink implements Service {
	readonly id: ServiceId;
	readonly claims = new Claims();
	readonly opened: (Opened & { bi: boolean })[] = [];
	readonly datagrams: [number, Uint8Array][] = [];
	port?: Port;

	constructor(id: ServiceId) {
		this.id = id;
	}

	attach(port: Port): Handler {
		this.port = port;
		return {
			uni: ({ type, buffer }) => void this.opened.push({ type, buffer, bi: false }),
			bi: ({ type, buffer }) => void this.opened.push({ type, buffer, bi: true }),
			datagram: (context, payload) => void this.datagrams.push([context, payload]),
		};
	}
}

test("everything leaves before the relay says anything", async () => {
	const { relay } = await linked(
		{ credential: Uint8Array.of(0, 1, 255), services: [new Switch()], implementation: "app/1" },
		false,
	);
	const sent = await relay.stream(StreamType.Setup);
	const body = (await sent.reader.message())?.rest();
	expect(body).toEqual(
		concat([varints(3, 5, 3), Uint8Array.of(0, 1, 255), varints(6, 1, 0x10, 8, 5), text("app/1")]),
	);
	expect(await sent.reader.chunk()).toBeUndefined();
	// It asks what the credential of its SETUP earns, and starts to route.
	const auth = await relay.stream(StreamType.Auth);
	expect((await auth.reader.message())?.remaining).toBe(0);
	const routes = await relay.stream(StreamType.Route);
	expect((await routes.reader.bytes(2)).rest()).toEqual(varints(0x10, 0));
});

describe("grants", () => {
	test("follow each verdict on the connection's own credential", async () => {
		const { link, relay } = await linked();
		const auth = await relay.grant({ dial: ["a"] });
		expect(await link.authorized()).toEqual({ ...NOTHING, dial: ["a"] });
		await auth.writer?.write(encodeAuthReply({ grant: { ...NOTHING, dial: ["b"] }, expires: 1000 }));
		await settle();
		expect(link.granted.peek().dial).toEqual(["b"]);
		expect(link.verdict.peek()?.expires?.eq(Manual.WALL_START.add(Duration.secs(1)))).toBe(true);
		await auth.writer?.write(encodeAuthReply({ refusal: { code: CloseCode.ExpiredCredential, reason: "late" } }));
		await settle();
		expect(link.granted.peek()).toEqual(NOTHING);
		expect(link.verdict.peek()).toEqual({ refusal: { code: CloseCode.ExpiredCredential, reason: "late" } });
		expect(link.signal.aborted).toBe(false);
	});

	test("may be refused, or go unanswered", async () => {
		const { link, relay } = await linked();
		const own = await relay.stream(StreamType.Auth);
		await own.writer?.write(encodeAuthReply({ refusal: { code: 2, reason: "no" } }));
		await expect(link.authorized()).rejects.toMatchObject({ code: 2, reason: "no" });
		const other = link.present(text("more"));
		await (await relay.stream(StreamType.Auth)).writer?.close();
		await expect(other.answered()).rejects.toMatchObject({ code: CloseCode.NotSupported });
		const lost = link.present(text("more"));
		link.close();
		await expect(lost.answered()).rejects.toMatchObject({ code: CloseCode.NoError });
	});

	test("add up across credentials, until one is withdrawn", async () => {
		const { link, relay } = await linked();
		await relay.grant({ dial: ["a"] });
		const more = link.present(text("more"));
		const auth = await relay.stream(StreamType.Auth);
		expect((await auth.reader.message())?.rest()).toEqual(text("more"));
		await auth.writer?.write(encodeAuthReply({ grant: { ...NOTHING, dial: ["b"] } }));
		await more.answered();
		expect(link.granted.peek().dial).toEqual(["a", "b"]);
		more.close();
		more.close();
		expect(link.granted.peek().dial).toEqual(["a"]);
		expect(await auth.reader.chunk()).toBeUndefined();
	});

	test("tell the relay what it may do, and each change to it", async () => {
		const { link, relay } = await linked({ grant: { dial: ["a", "a/b"] } });
		const { reader, writer } = await relay.bi(concat([varints(StreamType.Auth), encodeAuth()]));
		// Closing its side withdraws nothing of the connection's own.
		await writer.close();
		const next = async () => {
			const reply = await reader.typed();
			return reply && decodeAuthReply(reply.type, reply.body);
		};
		expect(await next()).toEqual({ grant: { ...NOTHING, dial: ["a"] }, expires: undefined });
		link.grant({ accept: [""] });
		expect(link.issued.peek()).toEqual({ ...NOTHING, accept: [""] });
		expect(await next()).toEqual({ grant: { ...NOTHING, accept: [""] }, expires: undefined });
		// A credential of the relay's own earns nothing more.
		const more = await relay.bi(concat([varints(StreamType.Auth), encodeAuth(text("x"))]));
		const refused = await more.reader.typed();
		expect(refused && decodeAuthReply(refused.type, refused.body).refusal?.code).toBe(CloseCode.NotSupported);
		// Those over with do not count toward how many it may hold.
		for (let at = 0; at < 40; at++) {
			const own = await relay.bi(concat([varints(StreamType.Auth), encodeAuth(at % 2 ? text("x") : undefined)]));
			await own.reader.typed();
			own.reader.cancel(new Error("enough"));
			await settle();
		}
		expect(link.signal.aborted).toBe(false);
		expect(() => link.grant({ dial: Array.from({ length: 20 }, (_, at) => `${at}${"x".repeat(4000)}`) })).toThrow(
			RangeError,
		);
	});
});

describe("dispatch", () => {
	const reserved = Array.from({ length: 14 }, (_, at) => 0x12 + at);

	test("refuses a type nothing here runs, that stream alone", async () => {
		const stream = new Switch();
		const reached: unknown[] = [];
		void stream
			.accept("")
			.next()
			.then((incoming) => reached.push(incoming));
		const { link, relay } = await linked({ services: [stream] });
		for (const type of [0x0, 0x6, 0xf, 0x11, ...reserved, 0x20, 0x3f, 0x40, 0x4000]) {
			const uni = await relay.uni(varints(type));
			expect(await reset(uni.closed)).toBe(ResetCode.NotSupported);
			const bi = await relay.bi(varints(type, 5, 0, 0, 0, 0, 0));
			expect(await reset(bi.writer.closed)).toBe(ResetCode.NotSupported);
			expect(await reset(bi.reader.chunk())).toBe(ResetCode.NotSupported);
		}
		// The Stream service has no unidirectional streams.
		expect(await reset((await relay.uni(varints(0x10))).closed)).toBe(ResetCode.NotSupported);
		await settle();
		expect(reached).toEqual([]);
		expect(link.signal.aborted).toBe(false);
	});

	test("hands each service its own streams and datagrams, once the relay's SETUP is in", async () => {
		const [stream, push] = [new Sink(0x10), new Sink(0x30)];
		const { link, relay } = await linked({ services: [stream, push] }, false);
		for (const type of [0x10, 0x30, 0x3f, 0x12]) {
			await relay.uni(varints(type, 1));
			await relay.bi(varints(type, 2));
		}
		await settle();
		expect([...stream.opened, ...push.opened]).toEqual([]);
		await relay.uni(setup([[6, [0x10, 0x30]]]), true);
		await settle();
		const of = (...types: number[]) =>
			types.flatMap((type) => [
				{ type, buffer: varints(1), bi: false },
				{ type, buffer: varints(2), bi: true },
			]);
		const sorted = (opened: Sink["opened"]) => opened.sort((a, b) => a.type - b.type || (a.bi ? 1 : -1));
		expect(sorted(stream.opened)).toEqual(of(0x10));
		expect(sorted(push.opened)).toEqual(of(0x30, 0x3f));

		const datagrams = relay.session.datagrams.writable.getWriter();
		for (const context of [0x10, 0x12, 0x31, 0x50]) await datagrams.write(varints(context, 9));
		await settle();
		expect(stream.datagrams).toEqual([[0x10, varints(9)]]);
		expect(push.datagrams).toEqual([[0x31, varints(9)]]);
		push.port?.sendDatagram(0x31, varints(8));
		expect((await relay.session.datagrams.readable.getReader().read()).value).toEqual(varints(0x31, 8));
		expect(link.signal.aborted).toBe(false);
	});

	test("ends a service the relay does not run", async () => {
		const [stream, push] = [new Sink(0x10), new Sink(0x30)];
		await linked({ services: [stream, push] }, setup([[6, [0x10]]]));
		await settle();
		expect(stream.port?.signal.aborted).toBe(false);
		expect(push.port?.signal.reason).toMatchObject({ code: ResetCode.NotSupported });
		await expect(push.port?.openBi()).rejects.toMatchObject({ code: ResetCode.NotSupported });
	});

	test("ends a service whose Route Stream the relay finishes", async () => {
		const stream = new Sink(0x10);
		const { link, relay } = await linked({ services: [stream] });
		await relay.uni(varints(StreamType.Route, 0x10, 0), true);
		await settle();
		expect(stream.port?.signal.aborted).toBe(true);
		expect(link.signal.aborted).toBe(false);
	});
});

test("two services of one number are refused, and let go", async () => {
	const services = [new Switch(), new Switch()];
	await expect(linked({ services })).rejects.toThrow("two services");
	await linked({ services: services.slice(0, 1) });
});

describe("violations close the link", () => {
	const cases: Record<string, (relay: Relay) => Promise<unknown>> = {
		"a second SETUP": (relay) => relay.uni(setup([])),
		"a bidirectional SETUP": (relay) => relay.bi(varints(StreamType.Setup)),
		"a bidirectional Route Stream": (relay) => relay.bi(varints(StreamType.Route)),
		"a unidirectional AUTH": (relay) => relay.uni(varints(StreamType.Auth)),
		"a unidirectional PROBE": (relay) => relay.uni(varints(StreamType.Probe)),
		"a second AUTH on a stream": (relay) =>
			relay.bi(concat([varints(StreamType.Auth), encodeAuth(), encodeAuth()])),
		"a second GOAWAY": async (relay) => {
			for (let at = 0; at < 2; at++) await relay.uni(concat([varints(StreamType.Goaway), encodeGoaway()]), true);
		},
		"a GOAWAY and more": (relay) => relay.uni(concat([varints(StreamType.Goaway), encodeGoaway(), varints(0)])),
		"a Route Stream of no service": (relay) => relay.uni(varints(StreamType.Route), true),
		"a second Route Stream": async (relay) => {
			for (let at = 0; at < 2; at++) await relay.uni(varints(StreamType.Route, 0x10, 0));
		},
		"a Route Stream that is reset": async (relay) => {
			const stream = await relay.uni(varints(StreamType.Route, 0x10, 0));
			await settle();
			await stream.abort();
		},
		"a claim nobody asked for": (relay) => relay.uni(varints(StreamType.Route, 0x10, 0, 4, 1, 0)),
		"a stopped Route Stream": async (relay) => {
			(await relay.stream(StreamType.Route)).reader.cancel(new Error("stop"));
		},
	};
	for (const [name, violate] of Object.entries(cases)) {
		test(name, async () => {
			const { link, relay } = await linked({ services: [new Switch()] });
			await ended(violate(relay));
			expect(await link.closed).toMatchObject({ code: CloseCode.ProtocolViolation });
			expect(await relay.session.closed).toMatchObject({ closeCode: CloseCode.ProtocolViolation });
		});
	}

	test("a SETUP with a Path", async () => {
		const { link } = await linked({}, setup([[2, text("/a")]]));
		expect(await link.closed).toMatchObject({ code: CloseCode.ProtocolViolation });
	});
});

describe("leaving", () => {
	test("hears where to go and when", async () => {
		const { link, relay } = await linked();
		// A URI of one byte and no timeout.
		await relay.uni(concat([varints(StreamType.Goaway, 3, 1), text("u"), varints(0)]), true);
		await link.draining.changed();
		expect(link.draining.peek()).toEqual({ uri: "u", timeout: undefined });
		expect(link.signal.aborted).toBe(false);
	});

	test("asks the relay to leave, and closes on one that stays", async () => {
		const { link, relay } = await linked();
		link.goaway(Duration.secs(5));
		link.goaway();
		const sent = await (await relay.stream(StreamType.Goaway)).reader.message();
		expect(sent && decodeGoaway(sent)).toEqual({ uri: undefined, timeout: Duration.secs(5) });
		await settle();
		await clock.advance(Duration.millis(4999));
		expect(link.signal.aborted).toBe(false);
		await clock.advance(Duration.millis(1));
		expect(await link.closed).toMatchObject({ code: CloseCode.GoawayTimeout });
	});

	test("a relay that never says who it is", async () => {
		const { link } = await linked({}, false);
		await clock.advance(Duration.secs(10));
		expect(await link.closed).toMatchObject({ code: CloseCode.ControlMessageTimeout });
	});

	test("carries the closing end's code and reason", async () => {
		const near = await linked();
		near.link.close(0x41, "done");
		near.link.close(0x42);
		expect(await near.relay.session.closed).toMatchObject({ closeCode: 0x41, reason: "done" });
		expect(await near.link.closed).toMatchObject({ code: 0x41, reason: "done" });
		const far = await linked({ services: [new Switch()] });
		far.relay.session.close({ closeCode: CloseCode.Unauthorized, reason: "revoked" });
		const closed = await far.link.closed;
		expect(closed).toBeInstanceOf(LinkError);
		expect(closed).toMatchObject({ code: CloseCode.Unauthorized, reason: "revoked" });
		expect(far.link.signal.reason).toBe(closed);
	});
});

describe("PROBE", () => {
	test("reports what the relay measures", async () => {
		const { link, relay } = await linked();
		const probing = await link.probe(100);
		const { reader, writer } = await relay.stream(StreamType.Probe);
		expect((await reader.message())?.rest()).toEqual(varints(100, 0, 0));
		await writer?.write(varints(3, 90, 20, 1));
		await probing.report.changed();
		expect(probing.report.peek()).toEqual({ bitrate: 90, rtt: Duration.millis(20), minRtt: Duration.ZERO });
		probing.target(120);
		expect((await reader.message())?.rest()).toEqual(varints(120, 0, 0));
		// A newer one takes over.
		await link.probe();
		expect(await reader.message()).toBeUndefined();
	});

	test("releases the old probe before waiting for a replacement stream", async () => {
		const { link, relay, client } = await linked();
		await link.probe();
		const { reader } = await relay.stream(StreamType.Probe);
		await reader.message();
		const open = client.createBidirectionalStream.bind(client);
		let released = false;
		client.createBidirectionalStream = async (options) => {
			// With no spare credit, the replacement can open only after the old stream ends.
			expect(await reader.message()).toBeUndefined();
			released = true;
			return open(options);
		};
		const replacement = link.probe();
		await settle();
		expect(released).toBe(true);
		(await replacement).close();
		link.close();
	});

	test("is refused by an end that measures nothing", async () => {
		const { link } = await linked({}, setup([]));
		await expect(link.probe()).rejects.toMatchObject({ code: CloseCode.NotSupported });
		const { link: near, relay } = await linked();
		const { reader } = await relay.bi(concat([varints(StreamType.Probe), encodeProbe({ bitrate: 1 })]));
		expect(await reset(reader.chunk())).toBe(ResetCode.NotSupported);
		expect(near.signal.aborted).toBe(false);
	});
});

test("a pinned certificate leaves no way around the pin", async () => {
	const webtransport = { serverCertificateHashes: ["00".repeat(32)] };
	// Bun has no WebTransport, and WebSocket cannot check the pin.
	await expect(connect({ url: "https://localhost:1", webtransport })).rejects.toThrow("not available");
});

test("a transport that speaks something else is closed", async () => {
	let closed = false;
	const { relay } = await linked();
	const transport = Object.create(relay.session, {
		protocol: { value: "moq-lite-07" },
		close: { value: () => (closed = true) },
		ready: { value: Promise.resolve() },
	});
	await expect(over(transport)).rejects.toMatchObject({ code: CloseCode.NotSupported });
	expect(closed).toBe(true);
});

test("claims count the last link once and follow its probe baseline", async () => {
	const service = new Sink(0x10);
	const seen: [number | undefined, number | undefined][] = [];
	service.claims.watch("", (event) => {
		if (event.type === "live") seen.push([event.claim.hops, event.claim.minRtt?.asMillis()]);
	});
	const { link, relay } = await linked({ services: [service] });
	const info = {
		epoch: 0n,
		cost: 1n,
		above: 0,
		unavailable: false,
		draining: false,
		priority: 0,
		hops: 2,
		minRtt: Duration.millis(30),
	};
	const send = await relay.routes(
		0x10,
		{ type: "ok" },
		{ type: "start", path: "cam", identity: "one", minted: false, info },
	);
	await settle();
	expect(seen).toEqual([[3, undefined]]);
	const probe = await link.probe();
	const { writer } = await relay.stream(StreamType.Probe);
	for (const minRtt of [
		Duration.millis(30),
		Duration.millis(10),
		Duration.millis(10),
		undefined,
		Duration.millis(10),
	]) {
		await writer?.write(encodeProbe({ minRtt }));
		await settle();
	}
	expect(seen).toEqual([
		[3, undefined],
		[3, 60],
		[3, 40],
		[3, undefined],
		[3, 40],
	]);
	await send({ type: "update", id: 0, info: { ...info, minRtt: Duration.millis(90) } });
	await settle();
	expect(seen.at(-1)).toEqual([3, 100]);
	const replacement = await link.probe();
	expect(seen.at(-1)).toEqual([3, undefined]);
	const next = await relay.stream(StreamType.Probe);
	await next.writer?.write(encodeProbe({ minRtt: Duration.ZERO }));
	await settle();
	probe.close();
	expect(seen.at(-1)).toEqual([3, 90]);
	replacement.close();
	await settle();
	expect(seen.at(-1)).toEqual([3, undefined]);
	link.close();
});
