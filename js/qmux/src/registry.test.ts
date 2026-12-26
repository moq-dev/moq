import { expect, test } from "bun:test";
import * as Frame from "./frame.ts";
import { resolveSubprotocols } from "./session.ts";
import { Cursor, VarInt } from "./varint.ts";

const registry = await Bun.file(new URL("../../../vectors/protocol/qmux.json", import.meta.url)).json();

test("QMux version preference, ALPN prefixes and sizes", () => {
	expect(resolveSubprotocols([], {}, false)).toEqual(registry.alpns);
	expect(resolveSubprotocols(["app"], { app: null }, true)).toEqual(registry.alpns.map((v: string) => `${v}.app`));
	expect(Frame.MAX_FRAME_SIZE).toBe(registry.limits.MAX_FRAME_SIZE);
	expect(Frame.DEFAULT_MAX_RECORD_SIZE).toBe(BigInt(registry.limits.DEFAULT_MAX_RECORD_SIZE));
});

test("QMux frame types and transport parameters", () => {
	const { parameters: p, frames: f } = registry;
	const version = "qmux-02";
	for (const [type, id] of [
		["ping_request", f.QX_PING_REQUEST],
		["ping_response", f.QX_PING_RESPONSE],
	] as const) {
		expect(new Cursor(Frame.encode({ type, sequence: 1n }, version)).varint()).toBe(BigInt(id));
	}
	// Give each parameter a distinct value so swapping two IDs also fails.
	const params = {
		maxIdleTimeout: 1n,
		initialMaxData: 2n,
		initialMaxStreamDataBidiLocal: 3n,
		initialMaxStreamDataBidiRemote: 4n,
		initialMaxStreamDataUni: 5n,
		initialMaxStreamsBidi: 6n,
		initialMaxStreamsUni: 7n,
		maxDatagramFrameSize: 8n,
		maxRecordSize: 20000n,
		resetStreamAt: true,
	};
	const bytes = Frame.encode({ type: "transport_parameters", params }, version);
	const cursor = new Cursor(bytes);
	expect(cursor.varint()).toBe(BigInt(f.QX_TRANSPORT_PARAMETERS));
	expect(Number(cursor.varint())).toBe(cursor.remaining);
	const invalid = bytes.slice();
	const values = new Map<bigint, bigint | null>();
	while (cursor.remaining) {
		const offset = bytes.length - cursor.remaining;
		const id = cursor.varint();
		if (id === BigInt(p.MAX_RECORD_SIZE)) VarInt.from(BigInt(p.APPLICATION_PROTOCOLS)).write(invalid, offset);
		const length = Number(cursor.varint());
		expect(values.has(id)).toBe(false);
		values.set(id, length ? new Cursor(cursor.take(length)).varint() : null);
	}
	expect(values).toEqual(
		new Map([
			[BigInt(p.MAX_IDLE_TIMEOUT), 1n],
			[BigInt(p.INITIAL_MAX_DATA), 2n],
			[BigInt(p.INITIAL_MAX_STREAM_DATA_BIDI_LOCAL), 3n],
			[BigInt(p.INITIAL_MAX_STREAM_DATA_BIDI_REMOTE), 4n],
			[BigInt(p.INITIAL_MAX_STREAM_DATA_UNI), 5n],
			[BigInt(p.INITIAL_MAX_STREAMS_BIDI), 6n],
			[BigInt(p.INITIAL_MAX_STREAMS_UNI), 7n],
			[BigInt(p.MAX_DATAGRAM_FRAME_SIZE), 8n],
			[BigInt(p.MAX_RECORD_SIZE), 20000n],
			[BigInt(p.RESET_STREAM_AT), null],
		]),
	);
	expect(Frame.decode(bytes, version)).toMatchObject({ type: "transport_parameters", params });
	// WebSocket negotiates the application protocol outside the parameter block.
	expect(() => Frame.decode(invalid, version)).toThrow();
});
