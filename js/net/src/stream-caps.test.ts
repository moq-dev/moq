import { afterAll, beforeAll, expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Auth from "./auth.ts";
import { SessionCode, StreamCode } from "./error.ts";
import { Connection as IetfConnection } from "./ietf/connection.ts";
import { RequestError, RequestOk } from "./ietf/request.ts";
import { SubscribeNamespace, SubscribeNamespaceEntry } from "./ietf/subscribe_namespace.ts";
import * as Ietf from "./ietf/version.ts";
import { AnnounceOk, AnnounceRequest, decodeAnnounceBroadcast } from "./lite/announce.ts";
import { AuthError, AuthMessage, AuthOk, decodeAuthReplyMaybe } from "./lite/auth.ts";
import { Connection } from "./lite/connection.ts";
import { Probe } from "./lite/probe.ts";
import { StreamId } from "./lite/stream.ts";
import { ALPN_05, ALPN_06, ALPN_07, Version } from "./lite/version.ts";
import { createMockTransportPair } from "./mock.ts";
import { Producer } from "./origin.ts";
import * as Path from "./path.ts";
import { Stream } from "./stream.ts";
import { MAX_AUTH_STREAMS, MAX_DISCOVERY_STREAMS } from "./util/limits.ts";

// Each stream a session's end cuts short is logged.
const muted = (["debug", "warn", "error"] as const).map((method) => spyOn(console, method));
beforeAll(() => {
	for (const spy of muted) spy.mockImplementation(() => {});
});
afterAll(async () => {
	await settle();
	for (const spy of muted) spy.mockRestore();
});

const url = new URL("https://relay.example/");

/** A session over a mock transport, publishing `room/cam` and serving whatever `open` sends it. */
function serve(alpn: string, version: Version, stats?: { smoothedRtt: number }) {
	const clock = new Manual();
	const installed = clock.install();
	const pair = createMockTransportPair(alpn, stats && { stats });
	const origin = new Producer();
	origin.route(Path.from("room/cam")).announce();
	const auth = new Auth.Handle();
	const connection = new Connection({
		url,
		quic: pair.server,
		version,
		client: false,
		publish: origin.consume(),
		handle: auth,
	});
	onTestFinished(() => {
		connection.abort();
		origin.close();
		installed.close();
	});
	const open = async (type: number) => {
		const stream = await Stream.open(pair.client, { version });
		await stream.writer.u53(type);
		return stream;
	};
	return { auth, clock, connection, open };
}

async function settle() {
	for (let i = 0; i < 10; i++) await yieldNow();
}

test("ANNOUNCE_REQUESTs may repeat a prefix, and one past the cap is reset alone", async () => {
	const version = Version.DRAFT_06;
	const { connection, open } = serve(ALPN_06, version);
	const watch = async () => {
		const stream = await open(StreamId.Announce);
		await new AnnounceRequest(Path.from("room")).encode(stream.writer, version);
		return stream;
	};
	const answered = async (stream: Stream) => {
		expect((await AnnounceOk.decode(stream.reader, version)).active).toBe(1);
		expect(await decodeAnnounceBroadcast(stream.reader, version)).toMatchObject({ suffix: Path.from("cam") });
	};
	const held: Stream[] = [];
	for (let i = 0; i < MAX_DISCOVERY_STREAMS; i++) held.push(await watch());
	await answered(held[0]);
	await answered(held[1]);

	const over = await open(StreamId.Announce);
	await expect(over.reader.u53()).rejects.toHaveProperty("code", StreamCode.NotSupported);

	held[0].close();
	await settle();
	await answered(await watch());
	await answered(held[MAX_DISCOVERY_STREAMS - 1]);
	expect(connection.closed.peek()).toBeUndefined();
});

test("an AUTH past the cap is refused undecided until another ends", async () => {
	const version = Version.DRAFT_07;
	const { auth, connection, open } = serve(ALPN_07, version);
	const requests = auth.requests();
	const present = async (token: string) => {
		const stream = await open(StreamId.Auth);
		await new AuthMessage(new TextEncoder().encode(token)).encode(stream.writer, version);
		return stream;
	};
	const held: Stream[] = [];
	for (let i = 0; i < MAX_AUTH_STREAMS; i++) held.push(await present("held"));
	for (const _ of held) {
		const request = await requests.next();
		request?.accept({ publish: Path.Prefixes.all(), subscribe: Path.Prefixes.all() });
	}
	expect(await decodeAuthReplyMaybe(held[0].reader, version)).toBeInstanceOf(AuthOk);

	// Refused without waiting for a token.
	const over = await open(StreamId.Auth);
	const refused = await decodeAuthReplyMaybe(over.reader, version);
	if (!(refused instanceof AuthError)) throw new Error("not refused");
	expect(refused.code).toBe(SessionCode.TooManyRequests);
	expect(refused.undecided()).toBe(true);
	expect(await decodeAuthReplyMaybe(over.reader, version)).toBeUndefined();
	await expect(over.writer.closed).rejects.toHaveProperty("code", StreamCode.Cancel);

	held[0].writer.close();
	await settle();
	await present("again");
	expect(new TextDecoder().decode((await requests.next())?.token)).toBe("again");
	expect(connection.closed.peek()).toBeUndefined();
});

test("a second PROBE stream replaces the first", async () => {
	const version = Version.DRAFT_05;
	const { clock, open } = serve(ALPN_05, version, { smoothedRtt: 12 });
	const first = await open(StreamId.Probe);
	await settle();
	await clock.advance(Duration.millis(100));
	expect((await Probe.decode(first.reader, version)).rtt).toBe(12);

	const second = await open(StreamId.Probe);
	await expect(first.reader.readAll()).rejects.toHaveProperty("code", StreamCode.Cancel);
	await clock.advance(Duration.millis(100));
	expect((await Probe.decode(second.reader, version)).rtt).toBe(12);
});

test("a SUBSCRIBE_NAMESPACE past the cap is refused inviting a retry", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const version = Ietf.Version.DRAFT_18;
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	const control = await Stream.open(pair.server, { version });
	const origin = new Producer();
	origin.route(Path.from("room")).announce();
	const connection = new IetfConnection({
		url,
		quic: pair.server,
		control,
		version,
		client: false,
		publish: origin.consume(),
		solicit: true,
	});
	onTestFinished(() => {
		connection.abort();
		origin.close();
		installed.close();
	});
	let requestId = 0n;
	const watch = async () => {
		const stream = await Stream.open(pair.client, { version });
		await stream.writer.u53(SubscribeNamespace.id);
		await new SubscribeNamespace({ namespace: Path.empty(), requestId }).encode(stream.writer, version);
		requestId += 2n;
		return stream;
	};
	const answered = async (stream: Stream) => {
		expect(await stream.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(stream.reader, version);
		expect(await stream.reader.u53()).toBe(SubscribeNamespaceEntry.id);
	};
	const held: Stream[] = [];
	for (let i = 0; i < MAX_DISCOVERY_STREAMS; i++) held.push(await watch());
	await answered(held[0]);

	const over = await watch();
	expect(await over.reader.u53()).toBe(RequestError.id);
	const refused = await RequestError.decode(over.reader, version);
	expect(refused.errorCode).toBe(0x9);
	expect(refused.retryInterval).toBeGreaterThan(0n);

	held[0].close();
	await settle();
	await answered(await watch());
	expect(connection.closed.peek()).toBeUndefined();
});
