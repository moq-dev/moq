import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";

import { ProtocolViolation, SessionCode, StreamCode, StreamError } from "../error.ts";
import { createMockTransportPair } from "../mock.ts";
import * as Path from "../path.ts";
import { Cursor, concat, encodeVarint, Reader, Stream, Writer } from "../stream.ts";
import { Timescale } from "../time.ts";
import * as Varint from "../varint.ts";
import { wireOf } from "../wire.ts";
import { Connection } from "./connection.ts";
import { fromRequestCode, IetfSessionCode, type RequestCondition } from "./error.ts";
import { Fetch, FetchOk } from "./fetch.ts";
import { decodeFill } from "./filter.ts";
import * as GoAway from "./goaway.ts";
import { framed, unframed } from "./message.test-util.ts";
import * as Message from "./message.ts";
import {
	decodeFetchObject,
	decodeObjectProperties,
	EndOfRange,
	FetchEndOfRange,
	FetchFrame,
	type FetchPosition,
	Frame,
	Group,
	type GroupFlags,
} from "./object.ts";
import { Parameters } from "./parameters.ts";
import * as Properties from "./properties.ts";
import { Publish, PublishDone } from "./publish.ts";
import * as Announce from "./publish_namespace.ts";
import { RequestError, RequestOk } from "./request.ts";
import * as Setup from "./setup.ts";
import { SetupOptions } from "./setup_options.ts";
import * as Subscribe from "./subscribe.ts";
import * as SubscribeNamespace from "./subscribe_namespace.ts";
import { MalformedAuthToken, type Token, unique } from "./token.ts";
import * as Track from "./track.ts";
import { ALPN, type IetfVersion, Version } from "./version.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

// Helper to create a writable stream that captures written data
function createTestWritableStream(): { stream: WritableStream<Uint8Array>; written: Uint8Array[] } {
	const written: Uint8Array[] = [];
	const stream = new WritableStream<Uint8Array>({
		write(chunk) {
			written.push(new Uint8Array(chunk));
		},
	});
	return { stream, written };
}

// Helper to concatenate written chunks
function concatChunks(chunks: Uint8Array[]): Uint8Array {
	const totalLength = chunks.reduce((sum, chunk) => sum + chunk.byteLength, 0);
	const result = new Uint8Array(totalLength);
	let offset = 0;
	for (const chunk of chunks) {
		result.set(chunk, offset);
		offset += chunk.byteLength;
	}
	return result;
}

// Helper to encode a versioned message
async function encodeVersioned<T extends { encode(w: Writer, v: IetfVersion): Promise<void> }>(
	message: T,
	version: IetfVersion,
): Promise<Uint8Array> {
	const { stream, written } = createTestWritableStream();
	const writer = new Writer(stream, version);
	await message.encode(writer, version);
	writer.close();
	await writer.closed;
	return concatChunks(written);
}

// Helper to decode a versioned message
async function decodeVersioned<T>(
	bytes: Uint8Array,
	decoder: (r: Reader, v: IetfVersion) => Promise<T>,
	version: IetfVersion,
): Promise<T> {
	const reader = new Reader(undefined, bytes, version);
	return await decoder(reader, version);
}

async function encodeFrameVersioned(frame: Frame, flags: GroupFlags, version: IetfVersion): Promise<Uint8Array> {
	const { stream, written } = createTestWritableStream();
	const writer = new Writer(stream, version);
	await frame.encode(writer, flags, version);
	writer.close();
	await writer.closed;
	return concatChunks(written);
}

async function encodeFetchFrameVersioned(
	frame: FetchFrame,
	position: FetchPosition,
	version: IetfVersion,
): Promise<Uint8Array> {
	const { stream, written } = createTestWritableStream();
	const writer = new Writer(stream, version);
	await frame.encode(writer, position, version);
	writer.close();
	await writer.closed;
	return concatChunks(written);
}

test("DEFAULT_PUBLISHER_PRIORITY has exact SUBSCRIBE_OK bytes per draft", async () => {
	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const) {
		const baseline = await encodeVersioned(new Subscribe.SubscribeOk({ trackAlias: 42n }), version);
		const encoded = await encodeVersioned(
			new Subscribe.SubscribeOk({ trackAlias: 42n, properties: { priority: 37 } }),
			version,
		);
		expect(encoded).toEqual(framed([...unframed(baseline, version), 0x0e, 37], version));
		const decoded = await decodeVersioned(encoded, Subscribe.SubscribeOk.decode, version);
		expect(decoded.properties.priority).toBe(37);
	}
});

test("DEFAULT_PUBLISHER_PRIORITY has exact PUBLISH bytes per draft", async () => {
	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const) {
		const fields = {
			requestId: 1n,
			trackNamespace: Path.from("ns"),
			trackName: "video",
			trackAlias: 42n,
			groupOrder: 2,
			contentExists: false,
			largest: undefined,
			forward: true,
		};
		const baseline = await encodeVersioned(new Publish(fields), version);
		const encoded = await encodeVersioned(new Publish({ ...fields, priority: 37 }), version);
		// The new property precedes GROUP_ORDER, so its delta changes 0x22 to 0x14.
		expect(encoded).toEqual(framed([...unframed(baseline, version).slice(0, -2), 0x0e, 37, 0x14, 2], version));
		const decoded = await decodeVersioned(encoded, Publish.decode, version);
		expect(decoded.priority).toBe(37);
	}
});

test("Message Parameters: Location preserves bigint precision", async () => {
	const largest = { groupId: 9007199254740993n, objectId: 9007199254740995n };
	const params = new Parameters();
	params.largest = largest;

	expect(params.largest).toEqual(largest);

	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
		const encoded = await encodeVersioned(params, version);
		const decoded = await decodeVersioned(encoded, Parameters.decode, version);
		expect(decoded.largest).toEqual(largest);
	}
});

test("Message Parameters: Location preserves full uint64 values", async () => {
	const largest = { groupId: 2n ** 64n - 1n, objectId: 2n ** 62n };
	const params = new Parameters();
	params.largest = largest;

	expect(params.largest).toEqual(largest);

	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
		const encoded = await encodeVersioned(params, version);
		const decoded = await decodeVersioned(encoded, Parameters.decode, version);
		expect(decoded.largest).toEqual(largest);
	}
});

test("PublishDone: preserves unknown statuses across supported versions", async () => {
	const versions = [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const;

	for (const version of versions) {
		const msg = new PublishDone({
			statusCode: 0xface,
			reasonPhrase: "extension",
		});

		const encoded = await encodeVersioned(msg, version);
		const decoded = await decodeVersioned(encoded, PublishDone.decode, version);
		expect(decoded.statusCode).toBe(0xface);
	}
});

// TRACK_STATUS_OK carries what SUBSCRIBE_OK would.
test("TrackStatusOk: round trip on every draft", async () => {
	const properties = { timescale: Timescale.MILLI, priority: 7, groupOrder: 0x02, maxCacheDuration: 1000n };
	for (const version of Object.values(Version)) {
		const msg = new Track.TrackStatusOk({
			largest: { groupId: 4n, objectId: 1n },
			properties,
		});
		const encoded = await encodeVersioned(msg, version);
		const decoded = await decodeVersioned(encoded, Track.TrackStatusOk.decode, version);

		expect(decoded.largest).toEqual({ groupId: 4n, objectId: 1n });
		expect(decoded.properties).toEqual(properties);
	}
});

// --- Leading-ones varint tests ---

test("Leading-ones varint: spec test vectors", () => {
	// Test vectors from draft-17 spec (Table 2)
	const cases: [Uint8Array, bigint][] = [
		[new Uint8Array([0x25]), 37n],
		[new Uint8Array([0x80, 0x25]), 37n], // non-minimal encoding of 37
		[new Uint8Array([0xbb, 0xbd]), 15_293n],
		[new Uint8Array([0xfa, 0xa1, 0xa0, 0xe4, 0x03, 0xd8]), 2_893_212_287_960n],
		[new Uint8Array([0xfe, 0xfa, 0x31, 0x8f, 0xa8, 0xe3, 0xca, 0x11]), 70_423_237_261_249_041n],
		[
			new Uint8Array([0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
			18_446_744_073_709_551_615n, // u64::MAX
		],
	];

	for (const [bytes, expected] of cases) {
		const [decoded, remain] = Varint.decodeLeadingOnes(bytes);
		expect(decoded).toBe(expected);
		expect(remain.length).toBe(0);
	}

	// Test minimal round-trip (skip non-minimal 0x8025 for 37, and u64::MAX which exceeds safe range)
	const roundTripCases: [Uint8Array, bigint][] = [
		[new Uint8Array([0x25]), 37n],
		[new Uint8Array([0xbb, 0xbd]), 15_293n],
		[new Uint8Array([0xfa, 0xa1, 0xa0, 0xe4, 0x03, 0xd8]), 2_893_212_287_960n],
		[new Uint8Array([0xfe, 0xfa, 0x31, 0x8f, 0xa8, 0xe3, 0xca, 0x11]), 70_423_237_261_249_041n],
	];

	for (const [expectedBytes, value] of roundTripCases) {
		const encoded = Varint.encodeLeadingOnes(value);
		expect(encoded).toEqual(expectedBytes);
	}
});

test("Leading-ones varint: boundary round-trips", () => {
	const cases: [bigint, number][] = [
		[(1n << 7n) - 1n, 1],
		[1n << 7n, 2],
		[(1n << 14n) - 1n, 2],
		[1n << 14n, 3],
		[(1n << 56n) - 1n, 8],
		[1n << 56n, 9],
	];

	for (const [value, expectedLen] of cases) {
		const encoded = Varint.encodeLeadingOnes(value);
		expect(encoded.length).toBe(expectedLen);

		const [decoded, remain] = Varint.decodeLeadingOnes(encoded);
		expect(decoded).toBe(value);
		expect(remain.length).toBe(0);
	}
});

test("Leading-ones varint: 0xFC is a 7-byte form on draft-18+", async () => {
	const value = 0x12_3456_789a_bcn;
	const bytes = new Uint8Array([0xfc, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc]);
	const [decoded, remain] = Varint.decodeLeadingOnes(bytes);
	expect(decoded).toBe(value);
	expect(remain.length).toBe(0);
	// The prefix alone is not rejected as reserved: it needs more bytes.
	expect(() => Varint.decodeLeadingOnes(bytes.subarray(0, 1))).toThrow(/buffer too short/);
	for (const version of [Version.DRAFT_18, Version.DRAFT_22]) {
		const reader = new Reader(undefined, bytes, version);
		expect(await reader.u62()).toBe(value);
		expect(await reader.done()).toBe(true);
	}
});

test("GoAway v18: carries the Request ID", async () => {
	const msg = new GoAway.GoAway({ newSessionUri: "moqt://relay.example/", timeout: 5000n, requestId: 1n });

	// Draft-18 (#1559) requires a trailing Request ID on the control stream.
	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const decoded = await decodeVersioned(encoded, GoAway.GoAway.decode, Version.DRAFT_18);
	expect(decoded.newSessionUri).toBe("moqt://relay.example/");
	expect(decoded.timeout).toBe(5000n);
	expect(decoded.requestId).toBe(1n);
});

test("GoAway v22: round trip without the Request ID", async () => {
	// Draft-22 has no Request ID: the body is just URI + timeout.
	const msg = new GoAway.GoAway({ newSessionUri: "moqt://relay.example/", timeout: 5000n });

	const encoded = await encodeVersioned(msg, Version.DRAFT_22);
	const decoded = await decodeVersioned(encoded, GoAway.GoAway.decode, Version.DRAFT_22);

	expect(decoded.newSessionUri).toBe("moqt://relay.example/");
	expect(decoded.timeout).toBe(5000n);
});

test("Setup: unified 0x2F00 round trip", async () => {
	const params = new SetupOptions();
	params.setVarint(8n, 2n);
	params.setBytes(7n, Uint8Array.of(65));
	params.setVarint(4n, 0n);
	const msg = new Setup.Setup({ parameters: params });

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	// Seven body bytes. Option IDs 4, 7 and 8 are deltas from the preceding ID.
	expect(encoded).toEqual(Uint8Array.of(0, 7, 4, 0, 3, 1, 65, 1, 2));
	const decoded = await decodeVersioned(encoded, Setup.Setup.decode, Version.DRAFT_18);

	expect(decoded.parameters.getVarint(4n)).toBe(0n);
	expect(decoded.parameters.getBytes(7n)).toEqual(Uint8Array.of(65));
	expect(decoded.parameters.getVarint(8n)).toBe(2n);
});

test("SubscribeUpdate v18: round trip", async () => {
	const msg = new Subscribe.SubscribeUpdate({ requestId: 42n });

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const reader = new Reader(undefined, encoded, Version.DRAFT_18);
	await reader.u16();
	expect(await reader.u62()).toBe(42n);

	const decoded = await decodeVersioned(encoded, Subscribe.SubscribeUpdate.decode, Version.DRAFT_18);

	expect(decoded.requestId).toBe(42n);
});

// --- TrackStatusRequest version-aware tests ---

test("TrackStatusRequest v18: round trip", async () => {
	const msg = new Track.TrackStatusRequest({ requestId: 3n, trackNamespace: Path.from("live"), trackName: "data" });

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const decoded = await decodeVersioned(encoded, Track.TrackStatusRequest.decode, Version.DRAFT_18);

	expect(decoded.requestId).toBe(3n);
	expect(decoded.trackNamespace).toBe("live" as Path.Valid);
	expect(decoded.trackName).toBe("data");
});

// --- Draft-18 message tests ---

test("Subscribe v18: round trip", async () => {
	const msg = new Subscribe.Subscribe({
		requestId: 1n,
		trackNamespace: Path.from("test"),
		trackName: "video",
		subscriberPriority: 128,
	});

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const decoded = await decodeVersioned(encoded, Subscribe.Subscribe.decode, Version.DRAFT_18);

	expect(decoded.requestId).toBe(1n);
	expect(decoded.trackNamespace).toBe("test" as Path.Valid);
	expect(decoded.trackName).toBe("video");
	expect(decoded.subscriberPriority).toBe(128);
});

test("SubscribeOk v18: no requestId", async () => {
	const msg = new Subscribe.SubscribeOk({ trackAlias: 42n });

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const decoded = await decodeVersioned(encoded, Subscribe.SubscribeOk.decode, Version.DRAFT_18);

	expect(decoded.trackAlias).toBe(42n);
});

// The regression from #3558: a draft-18 peer sends the Group as a two-byte varint, and reading
// the parameter as length-prefixed turned that first byte into a demand for 427 bytes of value,
// failing the message on a short buffer.
test("SubscribeOk v18: reads a multi-byte LARGEST_OBJECT group", async () => {
	const body = [
		0x04, // track alias
		0x01, // one message parameter
		0x09, // LARGEST_OBJECT
		0x81,
		0xab, // group 427, a two-byte leading-ones varint
		0x00, // object 0
	];
	const bytes = new Uint8Array([0x00, body.length, ...body]);

	const decoded = await decodeVersioned(bytes, Subscribe.SubscribeOk.decode, Version.DRAFT_18);
	expect(decoded.largest).toEqual({ groupId: 427n, objectId: 0n });
});

// GROUP_ORDER (0x22) is not a SUBSCRIBE_OK *message parameter*; a peer closes the session with
// PROTOCOL_VIOLATION when it sees one. The publisher's preference belongs in the DEFAULT_PUBLISHER_GROUP_ORDER track property, which shares the
// number 0x22 in the separate property registry.
test("SubscribeOk v18: group order is a track property, not a parameter", async () => {
	const msg = new Subscribe.SubscribeOk({ trackAlias: 42n, properties: { groupOrder: 0x02 } });

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	expect(Array.from(encoded)).toEqual([
		0x00,
		0x04, // u16 message length
		42, // track alias
		0x00, // zero message parameters
		0x22, // DEFAULT_PUBLISHER_GROUP_ORDER, the first (and only) track property
		0x02, // descending
	]);
});

// Only Ascending and Descending are defined, so 0x0 is a malformed message.
test("SubscribeOk v18: rejects a zero group order property", async () => {
	const body = [
		42, // track alias
		0x00, // zero message parameters
		0x22, // DEFAULT_PUBLISHER_GROUP_ORDER
		0x00, // invalid
	];
	const bytes = new Uint8Array([0x00, body.length, ...body]);

	await expect(decodeVersioned(bytes, Subscribe.SubscribeOk.decode, Version.DRAFT_18)).rejects.toThrow(
		"unknown group order",
	);
});

test("PublishNamespace v18: round trip", async () => {
	const msg = new Announce.PublishNamespace({ requestId: 5n, trackNamespace: Path.from("v18/broadcast") });
	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const decoded = await decodeVersioned(encoded, Announce.PublishNamespace.decode, Version.DRAFT_18);
	expect(decoded.requestId).toBe(5n);
	expect(decoded.trackNamespace).toBe("v18/broadcast" as Path.Valid);
});

test("Publish v18: round trip", async () => {
	const msg = new Publish({
		requestId: 7n,
		trackNamespace: Path.from("v18/ns"),
		trackName: "video",
		trackAlias: 1n,
		groupOrder: 2,
		contentExists: false,
		largest: undefined,
		forward: true,
	});

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const decoded = await decodeVersioned(encoded, Publish.decode, Version.DRAFT_18);

	expect(decoded.requestId).toBe(7n);
	expect(decoded.trackNamespace).toBe("v18/ns" as Path.Valid);
	expect(decoded.trackName).toBe("video");
	expect(decoded.trackAlias).toBe(1n);
	expect(decoded.forward).toBe(true);
});

test("PublishDone v18: no requestId", async () => {
	const msg = new PublishDone({ statusCode: 2, reasonPhrase: "track ended" });

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const decoded = await decodeVersioned(encoded, PublishDone.decode, Version.DRAFT_18);

	expect(decoded.statusCode).toBe(2);
	expect(decoded.reasonPhrase).toBe("track ended");
});

test("RequestOk v18: round trip", async () => {
	const msg = new RequestOk({});

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const decoded = await decodeVersioned(encoded, RequestOk.decode, Version.DRAFT_18);
	expect(decoded.parameters.largest).toBeUndefined();
});

// A REQUEST_UPDATE_OK or TRACK_STATUS_OK must carry LARGEST_OBJECT once the track has
// objects, so a REQUEST_OK with one decodes.
test("RequestOk: accepts LARGEST_OBJECT", async () => {
	const versions = [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const;
	for (const version of versions) {
		const bytes = framed([0x01, 0x09, 0x05, 0x03], version);
		const decoded = await decodeVersioned(bytes, RequestOk.decode, version);
		expect(decoded.parameters.largest).toEqual({ groupId: 5n, objectId: 3n });
	}
});

test("RequestError v18: no requestId, retry_interval still present", async () => {
	const msg = new RequestError({
		errorCode: 500,
		reasonPhrase: "boom",
		retryInterval: 1234n,
	});

	const encoded = await encodeVersioned(msg, Version.DRAFT_18);
	const decoded = await decodeVersioned(encoded, RequestError.decode, Version.DRAFT_18);

	expect(decoded.errorCode).toBe(500);
	expect(decoded.reasonPhrase).toBe("boom");
	expect(decoded.retryInterval).toBe(1234n);
});

test("GoAway v18: round trip (timeout field still present)", async () => {
	const msg = new GoAway.GoAway({ newSessionUri: "moqt://relay.example/", timeout: 5000n });

	const encoded = await encodeVersioned(msg, Version.DRAFT_22);
	const decoded = await decodeVersioned(encoded, GoAway.GoAway.decode, Version.DRAFT_22);

	expect(decoded.newSessionUri).toBe("moqt://relay.example/");
	expect(decoded.timeout).toBe(5000n);
});

test("SubscribeNamespace: message ID matches the draft registry", () => {
	expect(SubscribeNamespace.SubscribeNamespace.id).toBe(0x50);
});

test("SubscribeNamespace: round trip", async () => {
	const m = await encodeVersioned(
		new SubscribeNamespace.SubscribeNamespace({ namespace: Path.from("example/meeting"), requestId: 4n }),
		Version.DRAFT_18,
	);
	const dm = await decodeVersioned(m, SubscribeNamespace.SubscribeNamespace.decode, Version.DRAFT_18);
	expect(dm.requestId).toBe(4n);
	expect(dm.namespace).toBe("example/meeting" as Path.Valid);
});

// FORWARD is not a SUBSCRIBE_NAMESPACE parameter, so carrying one closes the session.
test("SubscribeNamespace: FORWARD is rejected", async () => {
	await expect(
		decodeVersioned(
			framed([0x01, 0x00, 0x01, 0x10, 0x00], Version.DRAFT_18),
			SubscribeNamespace.SubscribeNamespace.decode,
			Version.DRAFT_18,
		),
	).rejects.toThrow(ProtocolViolation);
});

// TRACK_NAMESPACE_PREFIX updates a SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS only, so a
// subscription's REQUEST_UPDATE carrying it closes the session instead of being acked.
test("Parameters: TRACK_NAMESPACE_PREFIX is not a subscription update parameter", async () => {
	// One parameter: TRACK_NAMESPACE_PREFIX (0x34), a one-field namespace "a".
	const block = new Uint8Array([0x01, 0x34, 0x01, 0x01, 0x61]);
	await expect(
		Parameters.decode(new Reader(undefined, block, Version.DRAFT_18), Version.DRAFT_18, "request-update"),
	).rejects.toThrow(ProtocolViolation);
});

// FIRST_OBJECT says the stream carries the subgroup from its first published object. It is
// the only signal that a group arrived with its head missing, so the value has to survive
// decode rather than being stripped along with the bit.
test("group flags round-trip firstObject", async () => {
	const makeGroup = (firstObject: boolean) =>
		new Group({
			trackAlias: 7n,
			groupId: 3n,
			subGroupId: 0n,
			publisherPriority: 0,
			flags: {
				hasExtensions: false,
				hasSubgroup: false,
				hasSubgroupObject: false,
				hasEnd: true,
				hasPriority: true,
				firstObject,
			},
		});

	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
		for (const firstObject of [true, false]) {
			const encoded = await encodeVersioned(makeGroup(firstObject), version);
			const decoded = await decodeVersioned(encoded, Group.decode, version);
			expect(decoded.flags.firstObject).toBe(firstObject);
		}
	}
});

// The End-of-Group header bit and an END_OF_GROUP (0x03) status are independent, so a
// publisher may send both. Either way the group ends on a payload-less frame.
test("Frame: END_OF_GROUP is accepted whether or not the header marks the end", async () => {
	const makeFlags = (hasEnd: boolean): GroupFlags => ({
		hasExtensions: false,
		hasSubgroup: false,
		hasSubgroupObject: false,
		hasEnd,
		hasPriority: true,
		firstObject: true,
	});

	// idDelta 0, zero-length payload, then the END_OF_GROUP status.
	const wire = new Uint8Array([0x00, 0x00, 0x03]);

	for (const hasEnd of [false, true]) {
		const decoded = await new Reader(undefined, wire, Version.DRAFT_22).decode((c) =>
			Frame.decode(c, makeFlags(hasEnd)),
		);

		// No payload is the group-end signal the subscriber breaks its read loop on.
		expect(decoded.payload).toBeUndefined();
		expect(decoded.endOfTrack).toBe(false);
	}

	// Status 0 on a marked stream is still an empty frame, not a group end.
	const empty = await new Reader(undefined, new Uint8Array([0x00, 0x00, 0x00]), Version.DRAFT_22).decode((c) =>
		Frame.decode(c, makeFlags(true)),
	);
	expect(empty.payload).toEqual(new Uint8Array(0));
	expect(empty.endOfTrack).toBe(false);
});

test("Frame decodes objects split at every byte", async () => {
	const flags: GroupFlags = {
		hasExtensions: true,
		hasSubgroup: false,
		hasSubgroupObject: false,
		hasEnd: true,
		hasPriority: true,
		firstObject: true,
	};
	const frames = [
		new Frame({ payload: new Uint8Array([1]), groupGap: 300n }),
		new Frame({ payload: new Uint8Array(300).fill(2) }),
	];
	const bytes = concatChunks(await Promise.all(frames.map((f) => encodeFrameVersioned(f, flags, Version.DRAFT_22))));
	const reader = new Reader(
		new ReadableStream<Uint8Array>({
			start(controller) {
				for (const byte of bytes) controller.enqueue(new Uint8Array([byte]));
				controller.close();
			},
		}),
		undefined,
		Version.DRAFT_22,
	);

	const decode = (c: Cursor) => Frame.decode(c, flags);
	for (const frame of frames) {
		const decoded = await reader.decodeMaybe(decode);
		expect(decoded?.payload).toEqual(frame.payload);
		expect(decoded?.groupGap).toBe(frame.groupGap);
	}
	expect(await reader.decodeMaybe(decode)).toBeUndefined();
});

// The properties block is sized on the wire, so a property running past it is malformed, not
// a reason to wait for more of the stream.
test("Frame rejects a property that runs past its block", async () => {
	const flags: GroupFlags = {
		hasExtensions: true,
		hasSubgroup: false,
		hasSubgroupObject: false,
		hasEnd: true,
		hasPriority: true,
		firstObject: true,
	};
	// Delta 0, a 2-byte block holding a Timestamp id and the first byte of a 2-byte value, a
	// 1-byte payload, then bytes the block must not borrow.
	const reader = new Reader(undefined, new Uint8Array([0, 2, 0x10, 0x80, 1, 0xaa, 0x01]), Version.DRAFT_22);
	await expect(reader.decode((c) => Frame.decode(c, flags))).rejects.toThrow("message is shorter than its fields");
});

test("Frame reads no time from a Timestamp, only a Prior Group ID Gap, on every draft", async () => {
	const flags: GroupFlags = {
		hasExtensions: true,
		hasSubgroup: false,
		hasSubgroupObject: false,
		hasEnd: true,
		hasPriority: true,
		firstObject: true,
	};
	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const) {
		for (const id of [0x06, 0x10, 0x3c]) {
			const reader = new Reader(undefined, new Uint8Array([0, 2, id, 42, 1, 0xaa]), version);
			const frame = await reader.decode((c) => Frame.decode(c, flags));
			expect(frame.payload).toEqual(new Uint8Array([0xaa]));
			expect(frame.groupGap).toBe(id === 0x3c ? 42n : undefined);
		}
	}
});

// A fetch stream's first object is the only one carrying absolute ids, so a wrong flag byte
// there silently renumbers every object after it. This codec is the sole serialization path
// for a served fill. Its priority is the track's, as a subgroup header's is: model priority
// 72 is wire 55, lower first.
test("FetchFrame: the first object carries its absolute ids and the rest inherit them", async () => {
	const frame = new FetchFrame({ payload: new Uint8Array([0xaa, 0xbb]), priority: 55 });

	// No properties: a fetch object sends no Timestamp.
	const first = await encodeFetchFrameVersioned(frame, { group: 7n, object: 3, first: true }, Version.DRAFT_22);
	expect(Array.from(first)).toEqual([
		0x1c, // GROUP_ID | OBJECT_ID | PRIORITY, without PROPERTIES
		7, // group id
		3, // object id
		55, // publisher priority
		0x02, // payload length
		0xaa,
		0xbb,
	]);

	// Same group and priority, and the object id is the prior one plus one, so only the
	// payload goes on the wire.
	const next = await encodeFetchFrameVersioned(frame, { group: 7n, object: 4, first: false }, Version.DRAFT_22);
	expect(Array.from(next)).toEqual([
		0x00, // subgroup zero, no fields present
		0x02,
		0xaa,
		0xbb,
	]);
});

// An End of Range names absolute ids wherever it falls and carries no payload length, as
// every implementation reads it (moq-wg/moq-transport#1861). Read as a delta, its group
// could never name the group it follows.
test("FetchEndOfRange: absolute ids and nothing after them", async () => {
	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const) {
		const reason = version === Version.DRAFT_18 ? EndOfRange.Unknown : EndOfRange.TimedOut;
		const { stream, written } = createTestWritableStream();
		const writer = new Writer(stream, version);
		await new FetchEndOfRange({ reason, group: 7n, object: 2n ** 62n - 1n }).encode(writer, version);
		writer.close();
		await writer.closed;

		const reader = new Reader(undefined, concatChunks(written), version);
		expect(await reader.u53()).toBe(reason);
		expect(await reader.u62()).toBe(7n);
		expect(await reader.u62()).toBe(2n ** 62n - 1n);
		expect(await reader.done()).toBe(true);
	}

	// Draft-18 has no Timed-Out marker; a FILL_TIMEOUT there reports Unknown.
	const marker = new FetchEndOfRange({ reason: EndOfRange.TimedOut, group: 0n, object: 0n });
	const { stream } = createTestWritableStream();
	await expect(marker.encode(new Writer(stream, Version.DRAFT_18), Version.DRAFT_18)).rejects.toThrow();
});

// The first object after an End of Range has no prior object's priority to inherit, but its
// group is still a delta from the marker's.
test("FetchFrame: the first object after an End of Range", async () => {
	const frame = new FetchFrame({ payload: new Uint8Array([0x01]), priority: 0 });
	const encoded = await encodeFetchFrameVersioned(
		frame,
		{ group: 9n, object: 0, first: true, previousGroup: 7n },
		Version.DRAFT_22,
	);
	// GROUP_ID | OBJECT_ID | PRIORITY, group 7 + 1 + 1, object 0, priority 0, then the payload.
	expect(Array.from(encoded)).toEqual([0x1c, 0x01, 0x00, 0x00, 0x01, 0x01]);
});

// A fetch object has no status field, unlike a subgroup object: a zero payload length is
// simply an empty object, and writing a status after it would desync the stream.
test("FetchFrame: an empty payload is a zero length, with no status byte", async () => {
	const frame = new FetchFrame({ payload: new Uint8Array(), priority: 0 });
	const encoded = await encodeFetchFrameVersioned(frame, { group: 1n, object: 0, first: true }, Version.DRAFT_22);

	expect(Array.from(encoded)).toEqual([
		0x1c,
		1, // group id
		0, // object id
		0, // publisher priority
		0x00, // payload length, and nothing follows
	]);
});

/** Request ID 1, Track Namespace ("live"), Track Name ("video"): the head of a SUBSCRIBE or draft-22 FETCH. */
const TRACK_HEAD = [0x01, 0x01, 0x04, ...new TextEncoder().encode("live"), 0x05, ...new TextEncoder().encode("video")];

// Every parameter draft-22 lets a SUBSCRIBE carry that we don't act on still decodes, with
// what we have to refuse recorded rather than failing the stream.
test("Subscribe draft-22: decodes every legal parameter", async () => {
	const body = framed(
		[
			...TRACK_HEAD,
			0x06, // Number of Parameters
			...[0x03, 0x03, 0x03, 0x00, 0xaa], // AUTHORIZATION TOKEN
			...[0x00, 0x03, 0x03, 0x00, 0xbb], // a second one, which the draft allows
			...[0x0d, 0x00], // FORWARD (0x10) = 0
			...[0x15, 0x03, 0x00, 0x00, 0x01], // SUBGROUP_FILTER (0x25)
			...[0x0d, 0x07], // NEW_GROUP_REQUEST (0x32)
			...[0x03, 0x00], // INCLUDE_PROPERTIES (0x35) = 0, a uint8
		],
		Version.DRAFT_22,
	);

	const msg = await decodeVersioned(body, Subscribe.Subscribe.decode, Version.DRAFT_22);
	expect(msg.forward).toBe(false);
	expect(msg.rangeFilters).toBe(true);
	expect(msg.propertiesWanted).toBe(false);
});

// An omitted SUBSCRIBER_PRIORITY means 128, not the unset 127, so a relay forwards it unchanged.
test("Subscribe: an omitted SUBSCRIBER_PRIORITY is 128", async () => {
	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
		const msg = await decodeVersioned(framed([...TRACK_HEAD, 0x00], version), Subscribe.Subscribe.decode, version);
		expect(msg.subscriberPriority).toBe(128);
	}
});

// INCLUDE_PROPERTIES is a uint8: one raw byte with no Length.
test("Subscribe v22: INCLUDE_PROPERTIES is a uint8", async () => {
	const msg = new Subscribe.Subscribe({
		requestId: 1n,
		trackNamespace: Path.from("live"),
		trackName: "video",
		subscriberPriority: 128,
		propertiesWanted: false,
	});
	const encoded = await encodeVersioned(msg, Version.DRAFT_22);
	expect(Array.from(encoded.slice(-2))).toEqual([0x13, 0x00]);
	expect(Array.from(encoded.slice(-3, -2))).not.toEqual([0x01]);
});

// FORWARD=0 decodes on every draft, so the request can be refused rather than failing.
test("Subscribe: FORWARD=0 decodes", async () => {
	for (const version of [Version.DRAFT_22, Version.DRAFT_23] as const) {
		const msg = new Subscribe.Subscribe({
			requestId: 1n,
			trackNamespace: Path.from("live"),
			trackName: "video",
			subscriberPriority: 128,
			forward: false,
		});
		const decoded = await decodeVersioned(await encodeVersioned(msg, version), Subscribe.Subscribe.decode, version);
		expect(decoded.forward).toBe(false);
	}
});

// A draft-22 FETCH names the track up front and carries its range in LOCATION_FILTER.
// Groups 128 through 130: the group takes two bytes, so a Length (4) and the Location
// Filter Type (0x03) differ, and reading one as the other misframes every parameter after it.
test("Fetch draft-22: decodes every legal parameter", async () => {
	const body = framed(
		[
			...TRACK_HEAD,
			0x07, // Number of Parameters
			...[0x03, 0x03, 0x03, 0x00, 0xaa], // AUTHORIZATION TOKEN
			...[0x07, 0x64], // FILL_TIMEOUT (0x0A)
			...[0x16, 0x40], // SUBSCRIBER_PRIORITY (0x20)
			...[0x01, 0x03, 0x80, 0x80, 0x00, 0x02], // LOCATION_FILTER (0x21)
			...[0x01, 0x01], // GROUP_ORDER (0x22)
			...[0x04, 0x02, 0x00, 0x05], // OBJECTID_FILTER (0x26)
			...[0x0f, 0x00], // INCLUDE_PROPERTIES (0x35)
		],
		Version.DRAFT_22,
	);

	const msg = await decodeVersioned(body, Fetch.decode, Version.DRAFT_22);
	expect(msg.requestId).toBe(1n);
});

// Draft-22's LOCATION_FILTER is a Location Filter Type with no Length, so Next Object is the
// single byte 0x05 and the parameter after it starts right behind it.
test("Subscribe draft-22: Next Object is 0x21 0x05", async () => {
	const body = framed(
		[
			...TRACK_HEAD,
			0x04, // Number of Parameters
			...[0x10, 0x01], // FORWARD (0x10) = 1
			...[0x10, 0x40], // SUBSCRIBER_PRIORITY (0x20) = 64
			...[0x01, 0x05], // LOCATION_FILTER (0x21): Next Object
			...[0x01, 0x02], // GROUP_ORDER (0x22) = Descending
		],
		Version.DRAFT_22,
	);

	const msg = await decodeVersioned(body, Subscribe.Subscribe.decode, Version.DRAFT_22);
	expect(msg.filter).toEqual({ kind: "nextObject" });
	expect(msg.subscriberPriority).toBe(64);
	expect(await encodeVersioned(msg, Version.DRAFT_22)).toEqual(body);
});

// TRACK_STATUS is identical to SUBSCRIBE on every draft, fields and parameters included.
test("TrackStatusRequest: carries SUBSCRIBE fields", async () => {
	const cases: [IetfVersion, number[]][] = [
		// AUTHORIZATION TOKEN and INCLUDE_PROPERTIES.
		[Version.DRAFT_22, [0x02, 0x03, 0x03, 0x03, 0x00, 0xaa, 0x32, 0x00]],
	];
	for (const [version, rest] of cases) {
		const msg = await decodeVersioned(
			framed([...TRACK_HEAD, ...rest], version),
			Track.TrackStatusRequest.decode,
			version,
		);
		expect(msg.trackName).toBe("video");
		expect(msg.propertiesWanted).toBe(version !== Version.DRAFT_22);
	}
});

// TRACK_PROPERTY_FILTER is legal only on SUBSCRIBE_TRACKS and its updates, so on a
// SUBSCRIBE or FETCH it stays a protocol violation rather than a per-request refusal.
test("TRACK_PROPERTY_FILTER is rejected on SUBSCRIBE and FETCH", async () => {
	// One parameter: TRACK_PROPERTY_FILTER (0x29), SetID 0, property type 2, from 0.
	const params = [0x01, 0x29, 0x03, 0x00, 0x02, 0x00];
	const body = framed([...TRACK_HEAD, ...params], Version.DRAFT_22);
	await expect(decodeVersioned(body, Subscribe.Subscribe.decode, Version.DRAFT_22)).rejects.toThrow();
	await expect(decodeVersioned(body, Fetch.decode, Version.DRAFT_22)).rejects.toThrow();
});

for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
	for (const kind of [0x20n, 0x21n, 0x9dn, 0x11cn]) {
		test(`SETUP ${version}: repeated unknown option ${kind}`, async () => {
			const { stream, written } = createTestWritableStream();
			const writer = new Writer(stream, version);
			await writer.u62(kind);
			for (let i = 0; i < 2; i++) {
				if (i > 0) await writer.u62(0n);
				if (kind % 2n === 0n) await writer.u62(1n);
				else {
					await writer.u53(1);
					await writer.u8(1);
				}
			}
			await writer.close();
			await writer.closed;
			await SetupOptions.decode(new Reader(undefined, concatChunks(written), version));
		});
	}
}

for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
	test(`SETUP ${version}: known options cannot repeat`, async () => {
		for (const bytes of [new Uint8Array([4, 1, 0, 2]), new Uint8Array([7, 1, 97, 0, 1, 98])]) {
			await expect(SetupOptions.decode(new Reader(undefined, bytes, version))).rejects.toThrow(/duplicate/);
		}
	});
	test(`SETUP ${version}: repeated unknown options still require complete values`, async () => {
		const bytes = new Uint8Array([0x21, 1, 97, 0, 2, 98]);
		await expect(SetupOptions.decode(new Reader(undefined, bytes, version))).rejects.toThrow();
	});
	test(`GROUP_ORDER ${version}: only ascending and descending are legal`, async () => {
		for (const value of [0, 3, 255]) {
			const bytes = new Uint8Array([1, 0x22, value]);
			await expect(Parameters.decode(new Reader(undefined, bytes, version), version)).rejects.toThrow(
				/group order/,
			);
		}
		for (const value of [1, 2]) {
			const bytes = new Uint8Array([1, 0x22, value]);
			const params = await Parameters.decode(new Reader(undefined, bytes, version), version);
			expect(params.groupOrder).toBe(value);
		}
	});
}

// Caller-selected SUBSCRIBE group order.
test.each([["v22", Version.DRAFT_22]] as const)(
	"Subscribe %s: group order defaults to descending",
	async (_name, version) => {
		const msg = new Subscribe.Subscribe({
			requestId: 1n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
		});
		expect(msg.groupOrder).toBe("descending");

		const encoded = await encodeVersioned(msg, version);
		const decoded = await decodeVersioned(encoded, Subscribe.Subscribe.decode, version);
		expect(decoded.groupOrder).toBe("descending");
	},
);

test.each([["v22", Version.DRAFT_22]] as const)(
	"Subscribe %s: a caller can request ascending group order",
	async (_name, version) => {
		const msg = new Subscribe.Subscribe({
			requestId: 1n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
			groupOrder: "ascending",
		});

		const encoded = await encodeVersioned(msg, version);

		// Differential, not a byte search: `toContain(1)` would pass on requestId 1n
		// alone. Encode the same message as descending and require that exactly one
		// byte moved, from 0x02 to 0x01.
		const descending = await encodeVersioned(
			new Subscribe.Subscribe({
				requestId: 1n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 128,
				groupOrder: "descending",
			}),
			version,
		);
		expect(encoded.length).toBe(descending.length);
		const differing = [...encoded].flatMap((byte, i) => (byte === descending[i] ? [] : [i]));
		expect(differing).toHaveLength(1);
		expect(encoded[differing[0]]).toBe(Subscribe.GroupOrder.Ascending);
		expect(descending[differing[0]]).toBe(Subscribe.GroupOrder.Descending);

		const decoded = await decodeVersioned(encoded, Subscribe.Subscribe.decode, version);
		expect(decoded.groupOrder).toBe("ascending");
	},
);

const DRAFTS = [
	[Version.DRAFT_18, ALPN.DRAFT_18],
	[Version.DRAFT_20, ALPN.DRAFT_20],
	[Version.DRAFT_22, ALPN.DRAFT_22],
	[Version.DRAFT_23, ALPN.DRAFT_23],
] as const;

/** A session in either role, with the peer's transport and its half of the SETUP stream. */
async function session(version: IetfVersion, alpn: string, client: boolean) {
	const pair = createMockTransportPair(alpn);
	const [quic, remote] = client ? [pair.client, pair.server] : [pair.server, pair.client];
	const control = await Stream.open(quic, { version });
	const peer = await Stream.accept(remote, version);
	if (!peer) throw new Error("no setup stream");
	const connection = new Connection({ url: new URL("https://example.com/"), quic, control, version, client });
	return { connection, remote, peer };
}

/** Concatenated varints, as `version` encodes them. */
const varints = (version: IetfVersion, ...values: (number | bigint)[]) =>
	concat(values.map((value) => encodeVarint(value, version)));

const MAX_U64 = (1n << 64n) - 1n;

for (const [version, alpn] of DRAFTS) {
	for (const client of [true, false]) {
		const role = client ? "client" : "server";
		const parity = client ? 1n : 0n;

		// One request each side dispatches through its own decoder, and the one only refused.
		for (const type of [Track.TrackStatusRequest.id, SubscribeNamespace.SUBSCRIBE_TRACKS_ID]) {
			const request = async (remote: WebTransport, requestId: bigint) => {
				const stream = await Stream.open(remote, { version });
				await stream.writer.u53(type);
				await Message.encode(stream.writer, async (body) => {
					await body.u62(requestId);
					await body.write(varints(version, 1, 1, 0x61, 1, 0x62, 0));
				});
				return stream;
			};

			test(`${alpn} ${role}: request 0x${type.toString(16)} IDs are bounded and of the peer's parity`, async () => {
				for (const bad of [parity ^ 1n, (1n << 62n) + parity]) {
					const { connection, remote } = await session(version, alpn, client);
					await request(remote, bad);
					expect((await remote.closed).closeCode).toBe(IetfSessionCode.InvalidRequestId);
					connection.abort();
				}
			});

			test(`${alpn} ${role}: request 0x${type.toString(16)} past a cutoff we named is refused`, async () => {
				const { connection, remote } = await session(version, alpn, client);
				const answer = async (requestId: bigint) => {
					const { reader } = await request(remote, requestId);
					expect(await reader.u53()).toBe(RequestError.id);
					const { errorCode, retryInterval } = await RequestError.decode(reader, version);
					return [fromRequestCode(errorCode, "track_status", version), retryInterval > 0n];
				};
				const served: [RequestCondition, boolean] =
					type === Track.TrackStatusRequest.id ? ["does_not_exist", true] : ["not_supported", false];
				// Only a draft-18 client's GOAWAY names one; anyone else keeps serving a handover.
				const frozen = client && version === Version.DRAFT_18;
				try {
					expect(await answer(parity + 4n)).toEqual(served);
					wireOf(connection).leave();
					// Below the cutoff, a reordered request still finishes.
					expect(await answer(parity + 2n)).toEqual(served);
					expect(await answer(parity + 6n)).toEqual(frozen ? ["going_away", true] : served);
				} finally {
					connection.abort();
				}
			});
		}

		test(`${alpn} ${role}: only a server's GOAWAY may name a new session`, async () => {
			const { connection, remote, peer } = await session(version, alpn, client);
			try {
				const msg = new GoAway.GoAway({ newSessionUri: "https://example.com/next" });
				await Message.write(peer.writer, GoAway.GoAway.id, msg, version);
				if (client) expect((await connection.draining).uri).toBe(msg.newSessionUri);
				else expect((await remote.closed).closeCode).toBe(SessionCode.ProtocolViolation);
			} finally {
				connection.abort();
			}
		});
	}

	// The answer fails only the read: the request is cancelled, not reset with a code the draft
	// gives another meaning, and the session stays up.
	for (const refused of ["SUBSCRIBE_OK", "TRACK_STATUS_OK", "FETCH_OK"] as const) {
		test(`${alpn}: a Mandatory Track Property in ${refused} cancels the request`, async () => {
			const { connection, remote } = await session(version, alpn, true);
			const mandatory = [...varints(version, 0x4000, 0)];
			const track = connection.consumeBroadcast("room").track("video");
			const accept = async (type: number, ok: number, body: number[]) => {
				const request = await Stream.accept(remote, version);
				if (!request) throw new Error("no request stream");
				expect(await request.reader.u53()).toBe(type);
				await Message.decode(request.reader, (rest) => rest.discard());
				await request.writer.u53(ok);
				await request.writer.write(framed(body, version));
				return request.reader;
			};
			const { SubscribeOk } = Subscribe;
			const { TrackStatusRequest, TrackStatusOk } = Track;
			const live = refused === "SUBSCRIBE_OK" ? track.subscribe() : undefined;
			const read = live ? live.closed : track.fetchGroup(1n).catch((err: unknown) => err);
			try {
				let reader: Reader;
				if (refused === "SUBSCRIBE_OK") {
					reader = await accept(Subscribe.Subscribe.id, SubscribeOk.id, [1, 0, ...mandatory]);
				} else if (refused === "TRACK_STATUS_OK") {
					reader = await accept(TrackStatusRequest.id, TrackStatusOk.id, [0, ...mandatory]);
				} else {
					await accept(TrackStatusRequest.id, TrackStatusOk.id, [0]);
					const end = version === Version.DRAFT_23 ? [] : [0, 1, 0];
					reader = await accept(Fetch.id, FetchOk.idFor(version), [...end, 0, ...mandatory]);
				}
				expect(await read).toMatchObject({ code: StreamCode.NotSupported });
				await expect(reader.closed).rejects.toMatchObject({ code: StreamCode.Cancel });
				expect(connection.closed.peek()).toBeUndefined();
			} finally {
				live?.close();
				connection.abort();
			}
		});
	}

	test(`${alpn}: SUBSCRIBE_OK, FETCH_OK and TRACK_STATUS_OK report a Mandatory Track Property`, async () => {
		const sealed = varints(version, 0x7ffe, 0);
		for (const [block, mandatory] of [
			[varints(version, 0x3ffe, 0), undefined],
			[varints(version, 0x4000, 0), 0x4000n],
			[varints(version, 0x7fff, 0), 0x7fffn],
			[varints(version, 0x8000, 0), undefined],
			[concat([varints(version, 0x0b, sealed.length), sealed]), 0x7ffen],
		] as const) {
			const read = (head: number[]) => new Reader(undefined, framed([...head, ...block], version), version);
			const fetch = version === Version.DRAFT_23 ? [0] : [0, 0, 0, 0];
			for (const { properties } of [
				await Subscribe.SubscribeOk.decode(read([1, 0]), version),
				await FetchOk.decode(read(fetch), version),
				await Track.TrackStatusOk.decode(read([0]), version),
			])
				expect(properties.mandatory).toBe(mandatory);
		}
	});

	test(`${alpn}: Track Properties and parameters are bounded`, async () => {
		const properties = (bytes: Uint8Array) => Properties.decode(new Reader(undefined, bytes, version));
		// Unknown properties may repeat, so only their count is bounded.
		const repeated = (count: number) => varints(version, 0x100, 0, ...new Array((count - 1) * 2).fill(0));
		await properties(repeated(64));
		await expect(properties(repeated(65))).rejects.toThrow("too many");
		await expect(properties(varints(version, MAX_U64 - 1n, 0, 2, 0))).rejects.toThrow("64 bits");
		const sealed = varints(version, MAX_U64 - 1n, 0, 2, 0);
		await expect(properties(concat([varints(version, 0x0b, sealed.length), sealed]))).rejects.toThrow("64 bits");

		for (const value of [0, 1]) await properties(varints(version, 0x30, value));
		await expect(properties(varints(version, 0x30, 2))).rejects.toThrow("DYNAMIC_GROUPS");
		await expect(properties(varints(version, 0x30, 1, 0, 1))).rejects.toThrow("repeated");

		const parameters = (bytes: Uint8Array) => Parameters.decode(new Reader(undefined, bytes, version), version);
		// Distinct AUTHORIZATION TOKENs, the one parameter every request may repeat.
		const tokens = (count: number) =>
			varints(version, count, ...Array.from({ length: count }, (_, i) => [i === 0 ? 3 : 0, 3, 3, 0, i]).flat());
		expect((await parameters(tokens(64))).tokens).toHaveLength(64);
		await expect(parameters(tokens(65))).rejects.toThrow("too many");
		await expect(parameters(varints(version, 2, 0x02, 0, MAX_U64, 0))).rejects.toThrow("64 bits");
	});

	test(`${alpn}: object properties that hold one value cannot repeat, sealed or not`, () => {
		const read = (bytes: Uint8Array) => decodeObjectProperties(new Cursor(bytes, version));
		for (const id of [0x3c, 0x3e, 0x40b6e, 0x40b72, 0x40b74]) {
			const once = varints(version, id, 0);
			read(once);
			const seal = concat([varints(version, 0x0b, once.length), once]);
			for (const twice of [
				concat([once, varints(version, 0, 0)]),
				concat([seal, varints(version, id - 0x0b, 0)]),
			]) {
				expect(() => read(twice)).toThrow(StreamError);
			}
		}
		expect(() => read(varints(version, MAX_U64 - 1n, 0, 2, 0))).toThrow("64 bits");
	});

	test(`${alpn}: only draft-18 lacks End of Timed-Out Range`, () => {
		const read = () => decodeFetchObject(new Cursor(varints(version, EndOfRange.TimedOut, 7, 3), version));
		if (version === Version.DRAFT_18) expect(read).toThrow(ProtocolViolation);
		else expect(read()).toEqual({ kind: "endOfRange", reason: EndOfRange.TimedOut, group: 7n, object: 3n });
	});

	test(`${alpn}: a filter's end group fits 64 bits`, async () => {
		const type = version === Version.DRAFT_20 ? [] : version === Version.DRAFT_18 ? [4] : [3];
		const read = (delta: bigint) => {
			const value = varints(version, ...type, MAX_U64 - 1n, 0, delta);
			const length = version <= Version.DRAFT_20 ? [value.length] : [];
			const bytes = concat([varints(version, 1, 0x21, ...length), value]);
			return Parameters.decode(new Reader(undefined, bytes, version), version);
		};
		expect((await read(1n)).subscriptionFilter).toMatchObject({ endGroup: MAX_U64 });
		await expect(read(2n)).rejects.toThrow("64 bits");
	});
}

test("FILL_PARAMETERS repeats only Range Filters", () => {
	for (const [version] of DRAFTS.slice(1)) {
		for (const id of [0x0a, 0x20]) {
			decodeFill(varints(version, 1, id, 1), version);
			expect(() => decodeFill(varints(version, 2, id, 1, 0, 1), version)).toThrow("duplicate");
		}
		expect(decodeFill(varints(version, 2, 0x25, 0, 0, 0), version).rangeFilters).toBe(true);
		expect(() => decodeFill(varints(version, 2, 0x20, 1, MAX_U64, 1), version)).toThrow("64 bits");
	}
});

test("AUTHORIZATION TOKENs repeat only with the same type and value", () => {
	const token = (kind: bigint, ...value: number[]): Token => ({ kind, value: Uint8Array.from(value) });
	unique([token(0n, 1, 23), token(0n, 12, 3), token(1n, 1, 23), token(0n), token(0n, 0)]);
	expect(() => unique([token(0n, 1, 23), token(0n), token(0n, 1, 23)])).toThrow(MalformedAuthToken);
	expect(() => unique([token(0n), token(0n)])).toThrow(MalformedAuthToken);
});

test("UNSUPPORTED_EXTENSION reads as not supported", () => {
	for (const [version] of DRAFTS) {
		for (const kind of ["subscribe", "fetch", "track_status", "publish"] as const)
			expect(fromRequestCode(0x33, kind, version)).toBe("not_supported");
	}
});
