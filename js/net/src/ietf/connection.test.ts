import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { exchangeSetup } from "../connection/handshake.ts";
import { defined } from "../defined.test-util.ts";
import { SessionCode } from "../error.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Stream, Writer } from "../stream.ts";
import { Timescale, Timestamp } from "../time.ts";
import { wireOf } from "../wire.ts";
import { Connection } from "./connection.ts";
import { IetfSessionCode } from "./error.ts";
import { Fetch, type FetchType } from "./fetch.ts";
import { GoAway } from "./goaway.ts";
import * as Message from "./message.ts";
import * as Namespace from "./namespace.ts";
import { Group } from "./object.ts";
import { RequestError, RequestOk } from "./request.ts";
import { Setup } from "./setup.ts";
import { SetupOption, SetupOptions } from "./setup_options.ts";
import { SubscribeOk } from "./subscribe.ts";
import { SUBSCRIBE_TRACKS_ID, SubscribeNamespace, SubscribeNamespaceEntry } from "./subscribe_namespace.ts";
import { TrackStatusRequest } from "./track.ts";
import { ALPN, type IetfVersion, Version } from "./version.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

const PADDING = 0x132b3e28n;

for (const [version, alpn] of [
	[Version.DRAFT_18, ALPN.DRAFT_18],
	[Version.DRAFT_20, ALPN.DRAFT_20],
	[Version.DRAFT_22, ALPN.DRAFT_22],
	[Version.DRAFT_23, ALPN.DRAFT_23],
] as const) {
	test(`leaving sends an empty-URI GOAWAY on the client SETUP stream on ${alpn}`, async () => {
		const pair = createMockTransportPair(alpn);
		const [server, client] = await Promise.all([
			exchangeSetup(pair.server, version, "test", { client: false }),
			exchangeSetup(pair.client, version, "test", { client: true }),
		]);
		const connection = new Connection({
			url: new URL("https://example.com"),
			quic: pair.client,
			control: client.control,
			version,
			client: true,
		});
		try {
			const status = async (requestId: bigint) => {
				const stream = await Stream.open(pair.server, { version });
				const request = new TrackStatusRequest({
					requestId,
					trackNamespace: Path.from("room"),
					trackName: "video",
				});
				await Message.write(stream.writer, TrackStatusRequest.id, request, version);
				expect(await stream.reader.u53()).toBe(RequestError.id);
				return RequestError.decode(stream.reader, version);
			};
			if (version === Version.DRAFT_18) await status(3n);
			wireOf(connection).leave();
			const reader = server.control.reader;
			expect(await reader.u53()).toBe(GoAway.id);
			const msg = await GoAway.decode(reader, version);
			expect(msg.newSessionUri).toBe("");
			expect(msg.timeout).toBe(0n);
			expect(msg.requestId).toBe(version === Version.DRAFT_18 ? 5n : undefined);
			if (version === Version.DRAFT_18) expect((await status(5n)).errorCode).toBe(0x6);
		} finally {
			connection.abort();
		}
	});
}

/** A server-side session over `version`, and a client uni stream that sends only `type`. */
async function openUni(
	version: IetfVersion,
	alpn: string,
	type: bigint,
): Promise<{ pair: ReturnType<typeof createMockTransportPair>; connection: Connection; writer: Writer }> {
	const pair = createMockTransportPair(alpn);
	const control = await Stream.open(pair.server, { version });
	const connection = new Connection({
		url: new URL("https://example.com"),
		quic: pair.server,
		control,
		version,
		client: false,
	});

	const writer = new Writer(await pair.client.createUnidirectionalStream(), version);
	await writer.u62(type);

	return { pair, connection, writer };
}

/** Padding is read to the end and dropped: no STOP_SENDING, and the session stays up. */
test("a padding stream is discarded", async () => {
	const { pair, connection, writer } = await openUni(Version.DRAFT_18, ALPN.DRAFT_18, PADDING);
	let closed = false;
	void pair.server.closed.then(() => {
		closed = true;
	});

	try {
		await writer.write(new Uint8Array(4096));
		writer.close();

		// A STOP_SENDING would reject this; a clean close means every byte was read.
		await writer.closed;

		// A session close would come from the same handler that read the stream.
		await yieldNow();
		expect(closed).toBe(false);
	} finally {
		connection.abort();
	}
});

/** An unknown or invalid stream type MUST close the session with PROTOCOL_VIOLATION. */
test("an unknown uni stream type closes the session", async () => {
	for (const [version, alpn, type] of [
		[Version.DRAFT_18, ALPN.DRAFT_18, 0n],
		// Past 2^53, so it cannot be read as a number.
		[Version.DRAFT_18, ALPN.DRAFT_18, 2n ** 53n],
		// A SUBGROUP_HEADER with the reserved SUBGROUP_ID_MODE (0b11).
		[Version.DRAFT_18, ALPN.DRAFT_18, 0x56n],
	] as const) {
		const logged = spyOn(console, "error").mockImplementation(() => void 0);
		const { pair, connection } = await openUni(version, alpn, type);

		try {
			const info = await pair.client.closed;
			expect(info.closeCode).toBe(SessionCode.ProtocolViolation);
		} finally {
			logged.mockRestore();
			connection.abort();
		}
	}
});

/** Unknown bidi message types close the session, including full-width varints. */
for (const [version, alpn] of [
	[Version.DRAFT_18, ALPN.DRAFT_18],
	[Version.DRAFT_22, ALPN.DRAFT_22],
] as const) {
	for (const type of [0n, 2n ** 53n]) {
		test(`unknown bidi type 0x${type.toString(16)} closes ${alpn}`, async () => {
			const logged = spyOn(console, "error").mockImplementation(() => void 0);
			const pair = createMockTransportPair(alpn);
			const control = await Stream.open(pair.server, { version });
			const connection = new Connection({
				url: new URL("https://example.com"),
				quic: pair.server,
				control,
				version,
				client: false,
			});

			try {
				const stream = await Stream.open(pair.client, { version });
				await stream.writer.u62(type);

				const info = await pair.client.closed;
				expect(info.closeCode).toBe(SessionCode.ProtocolViolation);
			} finally {
				logged.mockRestore();
				connection.abort();
			}
		});
	}
}

/**
 * Distinguish a missing broadcast from an unsupported listing. Both leave the session usable.
 */
for (const [version, alpn] of [
	[Version.DRAFT_18, ALPN.DRAFT_18],
	[Version.DRAFT_20, ALPN.DRAFT_20],
	[Version.DRAFT_22, ALPN.DRAFT_22],
	[Version.DRAFT_23, ALPN.DRAFT_23],
] as const) {
	test(`Missing broadcasts and SUBSCRIBE_TRACKS are refused on their own streams on ${alpn}`, async () => {
		const pair = createMockTransportPair(alpn);
		const control = await Stream.open(pair.server, { version });
		const connection = new Connection({
			url: new URL("https://example.com"),
			quic: pair.server,
			control,
			version,
			client: false,
		});

		const requests: ((writer: Writer, requestId: bigint) => Promise<void>)[] = [
			async (writer, requestId) => {
				await writer.u62(BigInt(SUBSCRIBE_TRACKS_ID));
				await Message.encode(writer, async (body) => {
					await body.u62(requestId);
					await Namespace.encode(body, Path.from("prefix"));
					await body.u53(0);
				});
			},
			async (writer, requestId) => {
				await writer.u62(BigInt(Fetch.id));
				const type: FetchType =
					version === Version.DRAFT_18
						? {
								kind: "standalone",
								trackNamespace: Path.from("room"),
								trackName: "video",
								start: { group: 0n, object: 0n },
								end: { group: 0n, object: 0n },
							}
						: {
								kind: "filtered",
								trackNamespace: Path.from("room"),
								trackName: "video",
								filter: { kind: "unfiltered" },
							};
				await new Fetch({ requestId, type }).encode(writer, version);
			},
		];
		try {
			// Each is refused again on a second request, spending its own Request ID.
			let requestId = 0n;
			for (const request of [...requests, ...requests]) {
				const stream = await Stream.open(pair.client, { version });
				await request(stream.writer, requestId);
				requestId += 2n;
				expect(await stream.reader.u53()).toBe(RequestError.id);
				expect((await RequestError.decode(stream.reader, version)).errorCode).toBe(
					request === requests[0] ? 0x3 : 0x10,
				);
				expect(await stream.reader.done()).toBe(true);
			}
		} finally {
			connection.abort();
		}
	});
}

test("SOLICIT does not authorize overlapping namespace requests", async () => {
	const version = Version.DRAFT_18;
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const control = await Stream.open(pair.server, { version });
	const connection = new Connection({
		url: new URL("https://example.com"),
		quic: pair.server,
		control,
		version,
		client: false,
		solicit: true,
	});
	try {
		expect(wireOf(connection).exclusive).toBe(true);
	} finally {
		connection.abort();
	}
});

/** A SUBSCRIBE_NAMESPACE always asks for namespaces, so it gets the ones we publish. */
test("SUBSCRIBE_NAMESPACE gets the published namespaces", async () => {
	const version = Version.DRAFT_18;
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const control = await Stream.open(pair.server, { version });
	const origin = new OriginProducer();
	origin.route(Path.from("room"), { hidden: true }).announce();
	const connection = new Connection({
		url: new URL("https://example.com"),
		quic: pair.server,
		control,
		version,
		client: false,
		publish: origin.consume(),
		solicit: true,
	});

	try {
		const stream = await Stream.open(pair.client, { version });
		await stream.writer.u53(SubscribeNamespace.id);
		await new SubscribeNamespace({ namespace: Path.empty(), requestId: 0n }).encode(stream.writer, version);

		expect(await stream.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(stream.reader, version);
		expect(await stream.reader.u53()).toBe(SubscribeNamespaceEntry.id);
		expect((await SubscribeNamespaceEntry.decode(stream.reader, version)).suffix).toBe(Path.from("room"));
	} finally {
		connection.abort();
		origin.close();
	}
});

/**
 * Padding and group streams that beat the peer's SETUP are held and classified once it
 * lands. The drafts say to buffer early data; failing the handshake over it broke a peer
 * that already held a subscription or probed for bandwidth straight away.
 */
test("uni streams before SETUP are held until it lands", async () => {
	const version = Version.DRAFT_18;
	const pair = createMockTransportPair(ALPN.DRAFT_18);

	const padding = new Writer(await pair.client.createUnidirectionalStream(), version);
	await padding.u62(PADDING);
	await padding.write(new Uint8Array(4096));
	padding.close();

	const group = new Writer(await pair.client.createUnidirectionalStream(), version);
	await new Group({
		trackAlias: 7n,
		groupId: 0n,
		subGroupId: 0n,
		publisherPriority: 128,
		flags: {
			hasExtensions: false,
			hasSubgroup: false,
			hasSubgroupObject: false,
			hasEnd: false,
			hasPriority: true,
			firstObject: true,
		},
	}).encode(group, version);

	const setup = new Writer(await pair.client.createUnidirectionalStream(), version);
	await setup.u53(Setup.id);
	const parameters = new SetupOptions();
	parameters.setBytes(SetupOption.Implementation, new TextEncoder().encode("test"));
	await new Setup({ parameters }).encode(setup, version);

	const { control, early, solicit, hidden, cluster } = await exchangeSetup(pair.server, version, "test", {
		client: false,
	});
	expect(early.length).toBe(2);

	let closed = false;
	void pair.server.closed.then(() => {
		closed = true;
	});

	const connection = new Connection({
		url: new URL("https://example.com"),
		quic: pair.server,
		control,
		early,
		solicit,
		hidden,
		cluster,
		version,
		client: false,
	});

	try {
		// A STOP_SENDING would reject this; a clean close means the padding was read to its end.
		await padding.closed;

		await yieldNow();
		expect(closed).toBe(false);
	} finally {
		connection.abort();
	}
});

/** An early stream that ends partway through its type died; it is skipped like an empty one. */
test("truncated uni stream before SETUP is skipped", async () => {
	const version = Version.DRAFT_18;
	const pair = createMockTransportPair(ALPN.DRAFT_18);

	// A two-byte varint prefix, then FIN.
	const truncated = new Writer(await pair.client.createUnidirectionalStream(), version);
	await truncated.write(new Uint8Array([0x80]));
	truncated.close();

	const setup = new Writer(await pair.client.createUnidirectionalStream(), version);
	await setup.u53(Setup.id);
	const parameters = new SetupOptions();
	parameters.setBytes(SetupOption.Implementation, new TextEncoder().encode("test"));
	await new Setup({ parameters }).encode(setup, version);

	const { early } = await exchangeSetup(pair.server, version, "test", { client: false });
	expect(early.length).toBe(0);
});

for (const [version, alpn] of [
	[Version.DRAFT_18, ALPN.DRAFT_18],
	[Version.DRAFT_22, ALPN.DRAFT_22],
] as const) {
	for (const [value, nested] of [
		[0, false],
		[3, false],
		[255, false],
		[0, true],
		[3, true],
		[255, true],
	] as const) {
		if (nested && version === Version.DRAFT_18) continue; // FILL_PARAMETERS starts in draft-22.
		test(`invalid ${nested ? "fill " : ""}GROUP_ORDER ${value} closes ${alpn}`, async () => {
			const logged = spyOn(console, "error").mockImplementation(() => void 0);
			const pair = createMockTransportPair(alpn);
			const control = await Stream.open(pair.server, { version });
			const connection = new Connection({
				url: new URL("https://example.com"),
				quic: pair.server,
				control,
				version,
				client: false,
			});
			try {
				const stream = await Stream.open(pair.client, { version });
				await stream.writer.u53(3);
				const params = nested ? [0x23, 3, 1, 0x22, value] : [0x22, value];
				const body = [0, 1, 1, 97, 1, 98, 1, ...params];
				await stream.writer.write(new Uint8Array([0, body.length, ...body]));
				const info = await pair.client.closed;
				expect(info.closeCode).toBe(SessionCode.ProtocolViolation);
			} finally {
				logged.mockRestore();
				connection.abort();
			}
		});
	}
}

/** A parameter block of AUTHORIZATION TOKENs. Each key is a delta from the one before, so a repeat is 0. */
function tokenParams(...tokens: (readonly number[])[]): number[] {
	return [tokens.length, ...tokens.flatMap((token, i) => [i > 0 ? 0 : 0x03, token.length, ...token])];
}

/** A SUBSCRIBE for `room/video` whose parameter block is `params`. */
function subscribeWith(params: readonly number[], requestId = 0): Uint8Array {
	const ascii = (text: string) => [...new TextEncoder().encode(text)];
	// Request ID, then the namespace and track name.
	const body = [requestId, 1, 4, ...ascii("room"), 5, ...ascii("video"), ...params];
	return new Uint8Array([0x03, 0, body.length, ...body]);
}

/** A SUBSCRIBE for `room/video` whose only parameter is an AUTHORIZATION TOKEN holding `token`. */
function subscribeWithToken(token: readonly number[]): Uint8Array {
	return subscribeWith(tokenParams(token));
}

/** An update to that SUBSCRIBE whose only parameters are AUTHORIZATION TOKENs holding `tokens`. */
function updateWithTokens(...tokens: (readonly number[])[]): Uint8Array {
	// Its own Request ID, which must be fresh: the subscription already spent 0.
	const body = [2, ...tokenParams(...tokens)];
	return new Uint8Array([0x02, 0, body.length, ...body]);
}

/**
 * A request's AUTHORIZATION TOKEN decodes by the SETUP option's rules, so one this endpoint
 * cannot use closes the session with the draft's code.
 */
for (const [version, alpn] of [[Version.DRAFT_22, ALPN.DRAFT_22]] as const) {
	for (const [name, token, code] of [
		["REGISTER", [0x01, 0x07, 0x00], IetfSessionCode.AuthTokenCacheOverflow],
		["DELETE", [0x00, 0x07], IetfSessionCode.UnknownAuthTokenAlias],
		["USE_ALIAS", [0x02, 0x07], IetfSessionCode.UnknownAuthTokenAlias],
		["USE_VALUE without a type", [0x03], IetfSessionCode.KeyValueFormatting],
		["an unknown alias type", [0x04, 0x00], IetfSessionCode.KeyValueFormatting],
	] as const) {
		test(`a request token with ${name} closes ${alpn}`, async () => {
			const logged = spyOn(console, "error").mockImplementation(() => void 0);
			const pair = createMockTransportPair(alpn);
			const control = await Stream.open(pair.server, { version });
			const connection = new Connection({
				url: new URL("https://example.com"),
				quic: pair.server,
				control,
				version,
				client: false,
			});
			try {
				const stream = await Stream.open(pair.client, { version });
				if (!stream) throw new Error("no control stream");
				await stream.writer.write(subscribeWithToken(token));

				const info = await pair.client.closed;
				expect(info.closeCode).toBe(code);
			} finally {
				logged.mockRestore();
				connection.abort();
			}
		});
	}
}

/**
 * An update's AUTHORIZATION TOKEN decodes like the request's, so one this endpoint cannot use
 * closes the session with the draft's code, not only the subscription it updates.
 */
for (const [version, alpn] of [[Version.DRAFT_22, ALPN.DRAFT_22]] as const) {
	for (const [name, token, code] of [
		["REGISTER", [0x01, 0x07, 0x00], IetfSessionCode.AuthTokenCacheOverflow],
		["DELETE", [0x00, 0x07], IetfSessionCode.UnknownAuthTokenAlias],
		["USE_ALIAS", [0x02, 0x07], IetfSessionCode.UnknownAuthTokenAlias],
		["USE_VALUE without a type", [0x03], IetfSessionCode.KeyValueFormatting],
	] as const) {
		test(`an update token with ${name} closes ${alpn}`, async () => {
			const logged = spyOn(console, "error").mockImplementation(() => void 0);
			const pair = createMockTransportPair(alpn);
			const control = await Stream.open(pair.server, { version });
			const origin = new OriginProducer();
			const broadcastRoute = origin.route(Path.from("room"));
			const broadcast = broadcastRoute.broadcast;
			defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
			const connection = new Connection({
				url: new URL("https://example.com"),
				quic: pair.server,
				control,
				version,
				client: false,
				publish: origin.consume(),
			});
			try {
				const stream = await Stream.open(pair.client, { version });
				if (!stream) throw new Error("no control stream");
				await stream.writer.write(subscribeWith([0]));
				expect(await stream.reader.u53()).toBe(SubscribeOk.id);
				await SubscribeOk.decode(stream.reader, version);
				await stream.writer.write(updateWithTokens(token));

				const info = await pair.client.closed;
				expect(info.closeCode).toBe(code);
			} finally {
				logged.mockRestore();
				connection.abort();
				origin.close();
			}
		});
	}
}

/** A server publishing `room/video`, and the client's stream to send requests on. */
async function serving(version: IetfVersion, alpn: string) {
	const pair = createMockTransportPair(alpn);
	const control = await Stream.open(pair.server, { version });
	const origin = new OriginProducer();
	const broadcastRoute = origin.route(Path.from("room"));
	const broadcast = broadcastRoute.broadcast;
	defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const connection = new Connection({
		url: new URL("https://example.com"),
		quic: pair.server,
		control,
		version,
		client: false,
		publish: origin.consume(),
	});
	const stream = await Stream.open(pair.client, { version });
	if (!stream) throw new Error("no control stream");
	const close = () => {
		connection.abort();
		origin.close();
	};
	return { pair, stream, close };
}

/** USE_VALUE, type 0, value 0xAA. */
const TOKEN = [0x03, 0x00, 0xaa] as const;

/**
 * Section 8.9: a request whose tokens repeat is rejected MALFORMED_AUTH_TOKEN, and the session
 * stays open for the next request.
 */
for (const [version, alpn] of [[Version.DRAFT_22, ALPN.DRAFT_22]] as const) {
	test(`a repeated request token rejects only the request ${alpn}`, async () => {
		const { pair, stream, close } = await serving(version, alpn);
		try {
			await stream.writer.write(subscribeWith(tokenParams(TOKEN, TOKEN)));
			expect(await stream.reader.u53()).toBe(RequestError.id);
			expect((await RequestError.decode(stream.reader, version)).errorCode).toBe(0x4);

			const next = await Stream.open(pair.client, { version });
			await next.writer.write(subscribeWith(tokenParams(TOKEN, [0x03, 0x00, 0xbb]), 2));
			expect(await next.reader.u53()).toBe(SubscribeOk.id);
			await SubscribeOk.decode(next.reader, version);
		} finally {
			close();
		}
	});
}

/** An update whose tokens repeat is answered MALFORMED_AUTH_TOKEN, not NOT_SUPPORTED. */
for (const [version, alpn] of [[Version.DRAFT_22, ALPN.DRAFT_22]] as const) {
	test(`a repeated update token is malformed ${alpn}`, async () => {
		const { stream, close } = await serving(version, alpn);
		try {
			await stream.writer.write(subscribeWith([0]));
			expect(await stream.reader.u53()).toBe(SubscribeOk.id);
			await SubscribeOk.decode(stream.reader, version);
			await stream.writer.write(updateWithTokens(TOKEN, TOKEN));
			expect(await stream.reader.u53()).toBe(RequestError.id);
			const error = await RequestError.decode(stream.reader, version);
			expect(error.errorCode).toBe(0x4);
		} finally {
			close();
		}
	});
}

/** Direct single-session consumeBroadcast subscribes without announcements or SUBSCRIBE_NAMESPACE. */
for (const [version, alpn] of [
	[Version.DRAFT_18, ALPN.DRAFT_18],
	[Version.DRAFT_22, ALPN.DRAFT_22],
] as const) {
	test(`consumeBroadcast subscribes directly without announcements on ${alpn}`, async () => {
		const pair = createMockTransportPair(alpn);
		const origin = new OriginProducer();
		const route = origin.route(Path.from("direct/stream"));
		const track = defined(route.broadcast.createTrack("video", { timescale: Timescale.MILLI }));

		const [serverSetup, clientSetup] = await Promise.all([
			exchangeSetup(pair.server, version, "test", { client: false }),
			exchangeSetup(pair.client, version, "test", { client: true }),
		]);
		const server = new Connection({
			url: new URL("https://example.com"),
			quic: pair.server,
			control: serverSetup.control,
			version,
			client: false,
			publish: origin.consume(),
		});
		const client = new Connection({
			url: new URL("https://example.com"),
			quic: pair.client,
			control: clientSetup.control,
			version,
			client: true,
		});

		try {
			const broadcast = client.consumeBroadcast("direct/stream");
			const sub = broadcast.track("video").subscribe();
			const group = track.appendGroup({
				payload: new TextEncoder().encode("direct-ietf"),
				timestamp: Timestamp.fromMillis(0),
			});
			group.finish();

			const received = await sub.recvGroup();
			expect(received).toBeDefined();
			const frame = await defined(received).readFrame();
			expect(new TextDecoder().decode(frame?.payload)).toBe("direct-ietf");
			sub.close();
			broadcast.close();
		} finally {
			client.abort();
			server.abort();
			route.broadcast.close();
			origin.close();
		}
	});
}
