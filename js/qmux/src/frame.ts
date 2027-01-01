import { TransportCode, TransportError } from "./error.ts";
import * as Stream from "./stream.ts";
import { Cursor, VarInt } from "./varint.ts";

/** The supported QMux wire formats. */
export type WireFormat = "qmux-00" | "qmux-01" | "qmux-02";

/** Maximum size of a single QMux frame on the wire.
 *
 * This is draft-00's `max_frame_size`, which bounds the whole frame. The
 * record-framed drafts supersede it with the negotiated `max_record_size`, so it
 * only bounds draft-00. */
export const MAX_FRAME_SIZE = 16384;

/** Send-only compatibility ceiling for STREAM payloads on the currently
 * supported wire formats.
 *
 * Released peers historically enforce this value on receive. A future QMux wire
 * version can remove the ceiling once it cannot negotiate with those peers.
 * Never use this value to validate inbound frames. */
export const MAX_FRAME_PAYLOAD = MAX_FRAME_SIZE - 32;

/** Largest value each varint width encodes (RFC 9000 §16). */
const VARINT_MAX = [63n, 16383n, 1073741823n, 4611686018427387903n];

/** Largest `n` with `n + varint(n).size() <= available`.
 *
 * The length varint's width depends on the payload it describes, so this is a
 * fixed point rather than a subtraction: at `available = 16384`, reserving four
 * bytes (the width of 16384 itself) yields 16380, but 16382 fits - its length
 * still encodes in two. Solve it by asking, for each width, what the largest
 * payload that width can describe *and* leave room for is, then take the best. */
function maxLengthPrefixedPayload(available: bigint): bigint {
	let best = 0n;
	for (const max of VARINT_MAX) {
		const width = BigInt(VarInt.from(max).size());
		if (available < width) break;
		const candidate = available - width < max ? available - width : max;
		// Skip a candidate this width cannot describe: a narrower varint means a
		// smaller width already covered it, exactly.
		if (VarInt.from(candidate).size() === Number(width) && candidate > best) best = candidate;
	}
	return best;
}

/** Largest STREAM payload that keeps the encoded frame within `budget` bytes.
 *
 * The budget is what the peer accepts for one frame - its `max_record_size` on
 * the record-framed drafts, {@link MAX_FRAME_SIZE} otherwise - so the frame's own
 * header comes out of it: the type, the stream ID, the offset and
 * the length varint. Header widths are the ones this frame actually encodes, not
 * a worst-case reservation. The session applies any send-only compatibility
 * ceiling after calculating this exact peer budget.
 *
 * `budget` and the result are `bigint`: `max_record_size` is a varint, so a peer
 * may advertise up to 2^62-1, which `number` cannot hold exactly. */
export function maxStreamPayload(_version: WireFormat, budget: bigint, id: Stream.Id, offset: bigint): bigint {
	const header = BigInt(1 + id.value.size());

	const fixed = header + BigInt(VarInt.from(offset).size());
	return maxLengthPrefixedPayload(budget > fixed ? budget - fixed : 0n);
}

/** Largest payload whose length-prefixed DATAGRAM frame (type, length varint, payload) fits in
 * `budget` bytes. `bigint` for the reason {@link maxStreamPayload} is. */
export function maxDatagramPayload(budget: bigint): bigint {
	return maxLengthPrefixedPayload(budget > 1n ? budget - 1n : 0n);
}

export interface Data {
	type: "stream";
	id: Stream.Id;
	/** Byte offset of this payload, absent when the frame omits the OFF bit.
	 * QMux senders always encode it, and receivers require it to continue the
	 * stream exactly. Senders released before offsets were encoded omit it on
	 * every frame, so an absent offset continues the stream instead. */
	offset?: bigint;
	data: Uint8Array;
	fin: boolean;
}

export interface ResetStream {
	type: "reset_stream";
	id: Stream.Id;
	code: VarInt;
	/** Final byte offset consumed by the send side. */
	finalSize: bigint;
	/** The Reliable Size of a RESET_STREAM_AT frame (0x24, draft-02); absent for a
	 * plain RESET_STREAM. The receiver delivers that many bytes before surfacing the
	 * reset, and accepts the frame only when it advertised the `reset_stream_at`
	 * transport parameter. */
	reliableSize?: bigint;
}

export interface StopSending {
	type: "stop_sending";
	id: Stream.Id;
	code: VarInt;
}

/** Transport CONNECTION_CLOSE (0x1c): a protocol violation or transport error the
 *  sender detected. The receiver *rejects* `closed`. Per RFC 9000 §19.19 the
 *  transport variant carries the Frame Type field (we always send 0). */
export interface ConnectionClose {
	type: "connection_close";
	code: VarInt;
	reason: string;
}

/** APPLICATION_CLOSE (0x1d): a graceful, app-initiated close carrying an
 *  application code/reason. The receiver *fulfills* `closed`. Per RFC 9000 §19.19
 *  the application variant omits the Frame Type field.
 *
 *  The close subtype, not the code, carries the fulfill/reject distinction -
 *  codes are application-defined, so a graceful close may use any value. */
export interface ApplicationClose {
	type: "application_close";
	code: VarInt;
	reason: string;
}

export interface MaxData {
	type: "max_data";
	max: bigint;
}

export interface MaxStreamData {
	type: "max_stream_data";
	id: Stream.Id;
	max: bigint;
}

interface MaxStreamsBidi {
	type: "max_streams_bidi";
	max: bigint;
}

interface MaxStreamsUni {
	type: "max_streams_uni";
	max: bigint;
}

interface DataBlocked {
	type: "data_blocked";
	limit: bigint;
}

interface StreamDataBlocked {
	type: "stream_data_blocked";
	id: Stream.Id;
	limit: bigint;
}

interface StreamsBlockedBidi {
	type: "streams_blocked_bidi";
	limit: bigint;
}

interface StreamsBlockedUni {
	type: "streams_blocked_uni";
	limit: bigint;
}

export interface TransportParameters {
	type: "transport_parameters";
	params: TransportParams;
}

/** An unreliable datagram (RFC 9221). */
export interface Datagram {
	type: "datagram";
	data: Uint8Array;
	/** Whether the frame carried an explicit length varint on the wire (the
	 * `0x31` form) rather than the no-length `0x30` form, whose payload is
	 * delimited by the enclosing record. We always *emit* `0x31`; decoders set
	 * this so the receive path can size the frame exactly for
	 * `max_datagram_frame_size` validation. Absent (encode side) means `0x31`. */
	lengthPrefixed?: boolean;
	/** Total encoded frame length, including the type and any length varint. */
	wireLength?: number;
}

export interface TransportParams {
	maxIdleTimeout: bigint;
	initialMaxData: bigint;
	initialMaxStreamDataBidiLocal: bigint;
	initialMaxStreamDataBidiRemote: bigint;
	initialMaxStreamDataUni: bigint;
	initialMaxStreamsBidi: bigint;
	initialMaxStreamsUni: bigint;
	/** RFC 9221 max_datagram_frame_size (ID 0x20); 0 = datagrams unsupported. */
	maxDatagramFrameSize: bigint;
	maxRecordSize: bigint;
	/** Whether we advertise support for *receiving* RESET_STREAM_AT frames, via
	 * the empty-valued `reset_stream_at` transport parameter (ID 0x1d). Only set
	 * on QMux draft-02. */
	resetStreamAt: boolean;
}

/** Default max_record_size per draft-01. */
export const DEFAULT_MAX_RECORD_SIZE = 16382n;

/** The most streams of one direction a QUIC stream ID can name (RFC 9000 §4.6). */
export const MAX_STREAMS = 1n << 60n;

/** A stream count from a frame, which may not name a stream ID past the varint range. */
function streamCount(value: bigint, code: number, what: string): bigint {
	if (value > MAX_STREAMS) throw new TransportError(code, `${what} exceeds 2^60`);
	return value;
}

export const DEFAULT_TRANSPORT_PARAMS: TransportParams = {
	maxIdleTimeout: 0n,
	initialMaxData: 0n,
	initialMaxStreamDataBidiLocal: 0n,
	initialMaxStreamDataBidiRemote: 0n,
	initialMaxStreamDataUni: 0n,
	initialMaxStreamsBidi: 0n,
	initialMaxStreamsUni: 0n,
	maxDatagramFrameSize: 0n,
	maxRecordSize: DEFAULT_MAX_RECORD_SIZE,
	resetStreamAt: false,
};

export const RECOMMENDED_TRANSPORT_PARAMS: TransportParams = {
	maxIdleTimeout: 30_000n,
	initialMaxData: 1_048_576n,
	initialMaxStreamDataBidiLocal: 262_144n,
	initialMaxStreamDataBidiRemote: 262_144n,
	initialMaxStreamDataUni: 262_144n,
	initialMaxStreamsBidi: 100n,
	initialMaxStreamsUni: 100n,
	maxDatagramFrameSize: DEFAULT_MAX_RECORD_SIZE,
	maxRecordSize: DEFAULT_MAX_RECORD_SIZE,
	resetStreamAt: false,
};

/** QX_PING frame (draft-01) */
interface PingRequest {
	type: "ping_request";
	sequence: bigint;
}

export interface PingResponse {
	type: "ping_response";
	sequence: bigint;
}

export type Any =
	| Data
	| ResetStream
	| StopSending
	| ConnectionClose
	| ApplicationClose
	| MaxData
	| MaxStreamData
	| MaxStreamsBidi
	| MaxStreamsUni
	| DataBlocked
	| StreamDataBlocked
	| StreamsBlockedBidi
	| StreamsBlockedUni
	| TransportParameters
	| PingRequest
	| PingResponse
	| Datagram;

export function encode(frame: Any, _version: WireFormat): Uint8Array {
	return encodeQMux(frame);
}

/** Returns true if the version uses the QMux Record framing layer and the
 * features introduced alongside it (QX_PING keep-alive, PADDING, datagrams,
 * max_record_size) - draft-01 and later. */
export function usesRecords(version: WireFormat): boolean {
	return version === "qmux-01" || version === "qmux-02";
}

// QX_PING frame type constants (draft-01)
const QX_PING_REQUEST = 0x348c67529ef8c7bdn;
const QX_PING_RESPONSE = 0x348c67529ef8c7ben;
// RESET_STREAM_AT (draft-ietf-quic-reliable-stream-reset), permitted by QMux
// draft-02. Decode-only: we accept it but never send it.
const RESET_STREAM_AT = 0x24n;
// max_record_size transport parameter ID
const MAX_RECORD_SIZE_ID = 0x0571c59429cd0845n;
// application_protocols transport parameter ID (QMux-specific, non-TLS ALPN).
// This implementation only runs over WebSocket, which negotiates the protocol
// via its subprotocol (ALPN), so receiving this parameter is a protocol error.
const APPLICATION_PROTOCOLS_ID = 0x3d4f9c2a8b1e6075n;
// reset_stream_at transport parameter ID (draft-ietf-quic-reliable-stream-reset):
// empty value, presence advertises support for receiving RESET_STREAM_AT.
const RESET_STREAM_AT_PARAM_ID = 0x1dn;

// The transport-parameter IDs we recognize. A repeat of any of these is a
// protocol error (matching the Rust decoder's DuplicateParam); unknown IDs are
// skipped and may repeat, per RFC 9000.
const RECOGNIZED_PARAM_IDS = new Set<bigint>([
	0x01n,
	0x04n,
	0x05n,
	0x06n,
	0x07n,
	0x08n,
	0x09n,
	0x20n,
	MAX_RECORD_SIZE_ID,
	APPLICATION_PROTOCOLS_ID,
	RESET_STREAM_AT_PARAM_ID,
]);

/** Encode varints, then an optional body, into one exactly sized buffer the caller owns. */
function build(fields: VarInt[], body?: Uint8Array): Uint8Array {
	let size = body?.byteLength ?? 0;
	for (const field of fields) size += field.size();
	const buffer = new Uint8Array(size);
	let offset = 0;
	for (const field of fields) offset = field.write(buffer, offset);
	if (body) buffer.set(body, offset);
	return buffer;
}

function encodeQMux(frame: Any): Uint8Array {
	switch (frame.type) {
		case "stream":
			// Always set OFF (0x04) and LEN (0x02), so another frame can follow in the record.
			return build(
				[
					VarInt.from(frame.fin ? 0x0f : 0x0e),
					frame.id.value,
					VarInt.from(frame.offset ?? 0n),
					VarInt.from(frame.data.byteLength),
				],
				frame.data,
			);

		case "reset_stream": {
			// A reliable size makes it a RESET_STREAM_AT; the session sends one only to a
			// peer that advertised `reset_stream_at`.
			const { reliableSize } = frame;
			if (reliableSize !== undefined && reliableSize > frame.finalSize) {
				throw new Error("RESET_STREAM_AT reliable_size exceeds final_size");
			}
			const fields = [
				VarInt.from(reliableSize === undefined ? 0x04n : RESET_STREAM_AT),
				frame.id.value,
				frame.code,
				VarInt.from(frame.finalSize),
			];
			if (reliableSize !== undefined) fields.push(VarInt.from(reliableSize));
			return build(fields);
		}

		case "stop_sending":
			return build([VarInt.from(0x05), frame.id.value, frame.code]);

		case "connection_close": {
			// CONNECTION_CLOSE (0x1c) carries the Frame Type field (RFC 9000 §19.19).
			// We don't track which frame tripped the error, so it's always 0 (PADDING).
			const body = new TextEncoder().encode(frame.reason);
			return build([VarInt.from(0x1c), frame.code, VarInt.from(0), VarInt.from(body.byteLength)], body);
		}

		case "application_close": {
			// APPLICATION_CLOSE (0x1d): no Frame Type field (RFC 9000 §19.19).
			const body = new TextEncoder().encode(frame.reason);
			return build([VarInt.from(0x1d), frame.code, VarInt.from(body.byteLength)], body);
		}

		case "max_data":
			return build([VarInt.from(0x10), VarInt.from(frame.max)]);

		case "max_stream_data":
			return build([VarInt.from(0x11), frame.id.value, VarInt.from(frame.max)]);

		case "max_streams_bidi":
			return build([VarInt.from(0x12), VarInt.from(frame.max)]);

		case "max_streams_uni":
			return build([VarInt.from(0x13), VarInt.from(frame.max)]);

		case "data_blocked":
			return build([VarInt.from(0x14), VarInt.from(frame.limit)]);

		case "stream_data_blocked":
			return build([VarInt.from(0x15), frame.id.value, VarInt.from(frame.limit)]);

		case "streams_blocked_bidi":
			return build([VarInt.from(0x16), VarInt.from(frame.limit)]);

		case "streams_blocked_uni":
			return build([VarInt.from(0x17), VarInt.from(frame.limit)]);

		case "transport_parameters": {
			const body = encodeTransportParams(frame.params);
			return build([VarInt.from(0x3f5153300d0a0d0an), VarInt.from(body.byteLength)], body);
		}

		case "ping_request":
			return build([VarInt.from(QX_PING_REQUEST), VarInt.from(frame.sequence)]);

		case "ping_response":
			return build([VarInt.from(QX_PING_RESPONSE), VarInt.from(frame.sequence)]);

		case "datagram":
			// Length-prefixed form (0x31), so another frame can follow in the record.
			return build([VarInt.from(0x31), VarInt.from(frame.data.byteLength)], frame.data);
	}
}

function encodeTransportParams(params: TransportParams): Uint8Array {
	// Each param: id(varint) + length(varint) + value(varint)
	const fields: VarInt[] = [];
	const param = (id: number | bigint, value: bigint) => {
		if (value === 0n) return;
		const encoded = VarInt.from(value);
		fields.push(VarInt.from(id), VarInt.from(encoded.size()), encoded);
	};

	param(0x01, params.maxIdleTimeout);
	param(0x04, params.initialMaxData);
	param(0x05, params.initialMaxStreamDataBidiLocal);
	param(0x06, params.initialMaxStreamDataBidiRemote);
	param(0x07, params.initialMaxStreamDataUni);
	param(0x08, params.initialMaxStreamsBidi);
	param(0x09, params.initialMaxStreamsUni);
	param(0x20, params.maxDatagramFrameSize);
	param(MAX_RECORD_SIZE_ID, params.maxRecordSize);

	// reset_stream_at: an empty-valued flag. Presence advertises that we accept
	// RESET_STREAM_AT frames; absence means we don't.
	if (params.resetStreamAt) fields.push(VarInt.from(RESET_STREAM_AT_PARAM_ID), VarInt.from(0));

	return build(fields);
}

/** Any failure inside the parameters, a bad varint included, is a TRANSPORT_PARAMETER_ERROR,
 *  as rs/qmux closes with. */
function decodeTransportParams(buffer: Uint8Array, records: boolean): TransportParams {
	try {
		return parseTransportParams(buffer, records);
	} catch (err) {
		throw new TransportError(
			TransportCode.TRANSPORT_PARAMETER_ERROR,
			err instanceof Error ? err.message : String(err),
		);
	}
}

function parseTransportParams(buffer: Uint8Array, records: boolean): TransportParams {
	const params = { ...DEFAULT_TRANSPORT_PARAMS };
	const seen = new Set<bigint>();
	const cursor = new Cursor(buffer);

	while (cursor.remaining > 0) {
		const id = cursor.varint();
		const paramData = cursor.take(Number(cursor.varint()));

		// Draft-00 has no records, so max_record_size is just another unknown parameter there.
		if (id === MAX_RECORD_SIZE_ID && !records) continue;

		// A repeated recognized parameter is a protocol error (mirrors Rust's
		// DuplicateParam). Unknown IDs fall through and may repeat.
		if (RECOGNIZED_PARAM_IDS.has(id)) {
			if (seen.has(id)) {
				throw new TransportError(
					TransportCode.TRANSPORT_PARAMETER_ERROR,
					`duplicate transport parameter 0x${id.toString(16)}`,
				);
			}
			seen.add(id);
		}

		// In-band ALPN negotiation is only valid on transports without their own
		// (TCP, Unix sockets). This implementation only runs over WebSocket, which
		// negotiates via its subprotocol, so the parameter must never appear.
		if (id === APPLICATION_PROTOCOLS_ID) {
			throw new TransportError(
				TransportCode.TRANSPORT_PARAMETER_ERROR,
				"unexpected application_protocols parameter over WebSocket",
			);
		}

		// reset_stream_at: presence-only. A non-empty value is a
		// TRANSPORT_PARAMETER_ERROR per the extension spec.
		if (id === RESET_STREAM_AT_PARAM_ID) {
			if (paramData.byteLength !== 0) {
				throw new TransportError(
					TransportCode.TRANSPORT_PARAMETER_ERROR,
					"reset_stream_at transport parameter must be empty",
				);
			}
			params.resetStreamAt = true;
			continue;
		}

		// QMux permits only a subset of the transport parameters defined by
		// QUIC v1. Unassigned IDs are extensions and remain ignorable.
		if (id === 0x00n || id === 0x02n || id === 0x03n || (id >= 0x0an && id <= 0x10n)) {
			throw new TransportError(
				TransportCode.TRANSPORT_PARAMETER_ERROR,
				`forbidden QUIC v1 transport parameter 0x${id.toString(16)}`,
			);
		}

		if (!RECOGNIZED_PARAM_IDS.has(id)) {
			continue;
		}

		const param = new Cursor(paramData);
		const paramValue = param.varint();
		if (param.remaining !== 0) {
			throw new TransportError(
				TransportCode.TRANSPORT_PARAMETER_ERROR,
				`transport parameter 0x${id.toString(16)} has trailing bytes`,
			);
		}

		switch (id) {
			case 0x01n:
				params.maxIdleTimeout = paramValue;
				break;
			case 0x04n:
				params.initialMaxData = paramValue;
				break;
			case 0x05n:
				params.initialMaxStreamDataBidiLocal = paramValue;
				break;
			case 0x06n:
				params.initialMaxStreamDataBidiRemote = paramValue;
				break;
			case 0x07n:
				params.initialMaxStreamDataUni = paramValue;
				break;
			case 0x08n:
				params.initialMaxStreamsBidi = streamCount(
					paramValue,
					TransportCode.TRANSPORT_PARAMETER_ERROR,
					"initialMaxStreamsBidi",
				);
				break;
			case 0x09n:
				params.initialMaxStreamsUni = streamCount(
					paramValue,
					TransportCode.TRANSPORT_PARAMETER_ERROR,
					"initialMaxStreamsUni",
				);
				break;
			case 0x20n:
				params.maxDatagramFrameSize = paramValue;
				break;
			case MAX_RECORD_SIZE_ID:
				params.maxRecordSize = paramValue;
				break;
			default:
				throw new TransportError(
					TransportCode.TRANSPORT_PARAMETER_ERROR,
					`unhandled recognized transport parameter 0x${id.toString(16)}`,
				);
		}
	}

	return params;
}

export function decode(buffer: Uint8Array, version: WireFormat): Any | null {
	if (buffer.length === 0) {
		throw new TransportError(TransportCode.FRAME_ENCODING_ERROR, "Invalid frame: empty buffer");
	}

	return decodeQMux(buffer, usesRecords(version));
}

/** A payload the session retains past the record it arrived in.
 *
 * A view keeps its whole backing buffer alive, so a tiny frame could pin a record
 * many times its size against credit that counts only the frame. Copy unless the
 * payload is most of the buffer, which also leaves at most one view per buffer: a
 * reader may transfer its payload without detaching another's.
 */
function own(payload: Uint8Array): Uint8Array {
	if (payload.byteLength * 2 > payload.buffer.byteLength) return payload;
	// Not `slice`, which Node's Buffer overrides to return a view.
	return new Uint8Array(payload);
}

/** Decode all frames from a QMux Record payload (draft-01).
 * A record contains one or more frames concatenated together.
 */
export function decodeRecord(buffer: Uint8Array): Any[] {
	const frames: Any[] = [];
	const cursor = new Cursor(buffer);
	while (cursor.remaining > 0) {
		const frame = decodeQMuxOne(cursor, true);
		if (frame !== null) {
			frames.push(frame);
			// The peer closed: whatever follows, malformed or not, must not hide why.
			if (frame.type === "application_close" || frame.type === "connection_close") break;
		}
	}
	return frames;
}

/** Decode a draft-00 message, which carries exactly one frame; a PADDING byte counts as one. */
function decodeQMux(buffer: Uint8Array, records: boolean): Any | null {
	const cursor = new Cursor(buffer);
	const frame = decodeQMuxOne(cursor, records);
	if (cursor.remaining > 0) {
		throw new TransportError(TransportCode.FRAME_ENCODING_ERROR, "draft-00 message carries more than one frame");
	}
	return frame;
}

/** Decode the next QMux frame, or null for PADDING. `records` is whether the draft has records. */
function decodeQMuxOne(cursor: Cursor, records: boolean): Any | null {
	const before = cursor.remaining;
	const frameType = cursor.varint();
	const streamId = () => new Stream.Id(new VarInt(cursor.varint()));

	// PADDING
	if (frameType === 0x00n) return null;

	// STREAM frames: 0x08-0x0f
	if (frameType >= 0x08n && frameType <= 0x0fn) {
		const flags = Number(frameType);
		const id = streamId();
		const offset = flags & 0x04 ? cursor.varint() : undefined;
		const len = flags & 0x02 ? Number(cursor.varint()) : cursor.remaining;
		return { type: "stream", id, offset, data: own(cursor.take(len)), fin: (flags & 0x01) !== 0 };
	}

	// RESET_STREAM
	if (frameType === 0x04n) {
		return { type: "reset_stream", id: streamId(), code: new VarInt(cursor.varint()), finalSize: cursor.varint() };
	}

	// RESET_STREAM_AT (draft-02): a reset that still delivers its first
	// reliable_size bytes. reliable_size > final_size is a FRAME_ENCODING_ERROR.
	if (frameType === RESET_STREAM_AT) {
		const id = streamId();
		const code = new VarInt(cursor.varint());
		const finalSize = cursor.varint();
		const reliableSize = cursor.varint();
		if (reliableSize > finalSize) {
			throw new TransportError(
				TransportCode.FRAME_ENCODING_ERROR,
				"RESET_STREAM_AT reliable_size exceeds final_size",
			);
		}
		return { type: "reset_stream", id, code, finalSize, reliableSize };
	}

	// STOP_SENDING
	if (frameType === 0x05n) {
		return { type: "stop_sending", id: streamId(), code: new VarInt(cursor.varint()) };
	}

	// CONNECTION_CLOSE / APPLICATION_CLOSE
	if (frameType === 0x1cn || frameType === 0x1dn) {
		const code = new VarInt(cursor.varint());
		// Frame Type field present only for 0x1c; 0x1d omits it (RFC 9000 §19.19).
		if (frameType === 0x1cn) cursor.varint();
		const reason = new TextDecoder().decode(cursor.take(Number(cursor.varint())));
		return { type: frameType === 0x1dn ? "application_close" : "connection_close", code, reason };
	}

	// MAX_DATA
	if (frameType === 0x10n) return { type: "max_data", max: cursor.varint() };

	// MAX_STREAM_DATA
	if (frameType === 0x11n) return { type: "max_stream_data", id: streamId(), max: cursor.varint() };

	// MAX_STREAMS
	if (frameType === 0x12n || frameType === 0x13n) {
		const max = streamCount(cursor.varint(), TransportCode.FRAME_ENCODING_ERROR, "MAX_STREAMS");
		return { type: frameType === 0x12n ? "max_streams_bidi" : "max_streams_uni", max };
	}

	// DATA_BLOCKED
	if (frameType === 0x14n) return { type: "data_blocked", limit: cursor.varint() };

	// STREAM_DATA_BLOCKED
	if (frameType === 0x15n) return { type: "stream_data_blocked", id: streamId(), limit: cursor.varint() };

	// STREAMS_BLOCKED
	if (frameType === 0x16n || frameType === 0x17n) {
		const limit = streamCount(cursor.varint(), TransportCode.FRAME_ENCODING_ERROR, "STREAMS_BLOCKED");
		return { type: frameType === 0x16n ? "streams_blocked_bidi" : "streams_blocked_uni", limit };
	}

	// QX_TRANSPORT_PARAMETERS
	if (frameType === 0x3f5153300d0a0d0an) {
		const params = decodeTransportParams(cursor.take(Number(cursor.varint())), records);
		return { type: "transport_parameters", params };
	}

	// QX_PING
	if (frameType === QX_PING_REQUEST) return { type: "ping_request", sequence: cursor.varint() };
	if (frameType === QX_PING_RESPONSE) return { type: "ping_response", sequence: cursor.varint() };

	// DATAGRAM without length - payload runs to the end of the record
	if (frameType === 0x30n) {
		const remaining = cursor.remaining;
		return {
			type: "datagram",
			data: own(cursor.take(remaining)),
			lengthPrefixed: false,
			wireLength: before - cursor.remaining,
		};
	}

	// DATAGRAM with length
	if (frameType === 0x31n) {
		const length = Number(cursor.varint());
		return {
			type: "datagram",
			data: own(cursor.take(length)),
			lengthPrefixed: true,
			wireLength: before - cursor.remaining,
		};
	}

	throw new TransportError(
		TransportCode.FRAME_ENCODING_ERROR,
		`Invalid QMux frame type: 0x${frameType.toString(16)}`,
	);
}
