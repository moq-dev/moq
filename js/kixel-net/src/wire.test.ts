// The golden vectors of rs/kixel-net/src/wire/tests.rs, so both ends agree byte for byte.
import { describe, expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { LinkError } from "./error.ts";
import {
	Decoder,
	type Dial,
	decodeAnswer,
	decodeAuthReply,
	decodeDial,
	decodeGoaway,
	decodeProbe,
	decodeRoute,
	decodeSetup,
	Encoder,
	encodeAnswer,
	encodeAuth,
	encodeAuthReply,
	encodeDial,
	encodeGoaway,
	encodeProbe,
	encodeRoute,
	encodeSetup,
	type Route,
} from "./wire.ts";

const text = (text: string) => [...new TextEncoder().encode(text)];
const bytes = (...parts: (number | string | readonly number[])[]) =>
	Uint8Array.from(parts.flatMap((part) => (typeof part === "string" ? text(part) : part)));
const body = (...parts: Parameters<typeof bytes>) => new Decoder(bytes(...parts));
const violates = (decode: () => unknown) => {
	let thrown: unknown;
	try {
		decode();
	} catch (err) {
		thrown = err;
	}
	expect(thrown).toBeInstanceOf(LinkError);
	expect((thrown as LinkError).code).toBe(0x3);
};

test("varints round trip at every length", () => {
	for (let shift = 0n; shift < 64n; shift++) {
		for (const value of [(1n << shift) - 1n, 1n << shift, ((1n << 64n) - 1n) >> shift]) {
			const encoded = new Encoder().varint(value).finish();
			const bits = value.toString(2).length;
			expect(encoded.length).toBe(bits > 56 ? 9 : Math.max(1, Math.ceil(bits / 7)));
			expect(new Decoder(encoded).varint()).toBe(value);
			for (let short = 0; short < encoded.length; short++)
				violates(() => new Decoder(encoded.subarray(0, short)).varint());
		}
	}
	// A longer form than a value needs still reads as the value.
	expect(body(0x80, 0x05).varint()).toBe(5n);
	expect(body(0xff, 0, 0, 0, 0, 0, 0, 0, 9).varint()).toBe(9n);
	expect(() => new Encoder().varint(1n << 64n)).toThrow(RangeError);
});

describe("SETUP", () => {
	test("encodes an edge", () => {
		expect(encodeSetup({ services: [] })).toEqual(bytes(1, 0));
		expect(encodeSetup({ credential: bytes("xyz"), services: [0x10, 0x20], implementation: "a/1 é/2" })).toEqual(
			bytes(20, 3, [5, 3], "xyz", [6, 2, 0x10, 0x20], [8, 8], "a/1 ", [0xc3, 0xa9], "/2"),
		);
	});

	test("decodes a relay, ignoring what it does not know", () => {
		const setup = decodeSetup(
			body(
				[9, 1, 1, 9, 3, 1, 3, 4, 1, 0, 5, 1, 7, 6, 3, 0x10, 0x12, 0x20, 7, 1, 5, 8, 3],
				"a/1",
				[9, 1, 0x20, 0x60, 2, 1, 2],
			),
		);
		expect(setup).toEqual({
			routing: true,
			cost: 3n,
			priority: -128,
			services: new Set([0x10, 0x12, 0x20]),
			probe: "increase",
			implementation: "a/1",
		});
		expect(decodeSetup(body(0))).toEqual({
			routing: false,
			cost: 1n,
			priority: 0,
			services: new Set(),
			probe: "none",
		});
	});

	test("refuses nonsense", () => {
		for (const nonsense of [
			[],
			[2, 1, 1],
			[0, 0],
			[2, 1, 1, 1, 1, 1, 1],
			[2, 0x60, 0, 0x60, 0],
			[1, 1, 1, 0],
			[1, 1, 0],
			[1, 1, 2, 1, 1],
			// Only a client sends a Path.
			[1, 2, 1, 47],
			[1, 3, 1, 0],
			[1, 4, 0],
			[1, 5, 0],
			[1, 8, 0],
			[1, 8, 1, 0xff],
		])
			violates(() => decodeSetup(body(nonsense)));
		expect(() => encodeSetup({ services: [], implementation: "x".repeat(1025) })).toThrow(RangeError);
	});
});

test("AUTH and its replies", () => {
	expect(encodeAuth()).toEqual(bytes(0));
	expect(encodeAuth(bytes("xy"))).toEqual(bytes(2, "xy"));
	const none = { publish: [], subscribe: [], dial: [], accept: [], push: [], listen: [] };
	const grant = { ...none, publish: ["a"], subscribe: [""], push: ["b"] };
	const ok = bytes([1, 1], "a", [1, 0, 0, 0, 1, 1], "b", [0, 0x83, 0xe8]);
	expect(encodeAuthReply({ grant, expires: 1000 })).toEqual(bytes([0, ok.length], [...ok]));
	expect(decodeAuthReply(0n, new Decoder(ok))).toEqual({ grant, expires: 1000 });
	const refusal = { code: 2, reason: "no" };
	expect(encodeAuthReply({ refusal })).toEqual(bytes([1, 4, 2, 2], "no"));
	expect(decodeAuthReply(1n, body([2, 2], "no"))).toEqual({ refusal });

	violates(() => decodeAuthReply(2n, body()));
	violates(() => decodeAuthReply(0n, body([9, 0])));
	violates(() => decodeAuthReply(0n, body([0, 0, 0, 0, 0, 0, 0, 0])));
	violates(() => decodeAuthReply(0n, body([1, 1], "*", [0, 0, 0, 0, 0, 0])));
	violates(() => decodeAuthReply(0n, body([0, 0, 0, 0, 0, 0, 0xff, 1, 0, 0, 0, 0, 0, 0, 0])));
	violates(() => decodeAuthReply(1n, body([0xf1, 0, 0, 0, 0, 0])));
});

test("PROBE and GOAWAY", () => {
	expect(encodeProbe({ bitrate: 100 })).toEqual(bytes(3, 100, 0, 0));
	for (const [minRtt, wire] of [
		[undefined, 0],
		[Duration.ZERO, 1],
		[Duration.millis(15), 16],
	] as const) {
		const report = { bitrate: 100, rtt: Duration.millis(20), minRtt };
		expect(encodeProbe(report)).toEqual(bytes(3, 100, 20, wire));
		expect(decodeProbe(body(100, 20, wire))).toEqual(report);
	}
	expect(decodeProbe(body(0, 0, 0))).toEqual({});
	violates(() => decodeProbe(body(100, 20)));
	expect(encodeGoaway()).toEqual(bytes(2, 0, 0));
	expect(encodeGoaway(Duration.millis(4))).toEqual(bytes(2, 0, 5));
	expect(decodeGoaway(body(1, "u", 5))).toEqual({ uri: "u", timeout: Duration.millis(4) });
	expect(decodeGoaway(body(0, 0))).toEqual({});
	violates(() => decodeGoaway(body(0, 0, 0)));
});

test("Route Stream messages", () => {
	const info = {
		epoch: 5n,
		cost: 7n,
		hops: 32,
		minRtt: Duration.ZERO,
		above: 1,
		unavailable: false,
		draining: true,
		priority: -1,
	};
	const claim = [5, 7, 1, 0b010, 127, 0, 33, 1];
	const golden: [Route, number, Uint8Array][] = [
		[{ type: "start", path: "a/b", identity: "i", minted: false, info }, 0, bytes(3, "a/b", 1, "i", 0, claim)],
		[{ type: "end", id: 4, lost: true }, 1, bytes(4, 1)],
		[{ type: "update", id: 4, info }, 2, bytes(4, claim)],
		[{ type: "synced", prefix: 2 }, 4, bytes(2)],
		[
			{
				type: "request",
				remove: [0, 3],
				add: [
					{ path: "a", hidden: true },
					{ path: "", hidden: false },
				],
			},
			5,
			bytes(2, 0, 3, 2, 1, "a", 1, 0, 0),
		],
		[{ type: "ok" }, 6, bytes()],
	];
	for (const [route, type, encoded] of golden) {
		expect(encodeRoute(route)).toEqual(bytes(type, encoded.length, [...encoded]));
		expect(decodeRoute(BigInt(type), new Decoder(encoded))).toEqual(route);
	}
	// A relay's claims say which relays they came through, which an edge has no use for.
	expect(decodeRoute(2n, body(4, 5, 7, 1, 0b010, 127, 2, 3, 9, 33, 1))).toEqual({ type: "update", id: 4, info });

	const nonsense: [number, ...number[]][] = [
		[0x0b],
		[6, 0],
		[1, 4, 2],
		[5, 9, 0],
		[5, 0, 9, 0, 0],
		[2, 0, 0, 0, 0, 0b1000, 128, 0, 0, 0],
		[0, 1, 47, 1, 105, 0, 0, 0, 0, 0, 128, 0, 0, 0],
		[0, 1, 97, 1, 105, 0, 0, 0, 2, 0, 128, 0, 0, 0],
		[2, 0, 0, 0, 0, 0, 128, 1, 0, 0, 0],
		[2, 0, 0, 0, 0, 0, 128, 0, 34, 1],
		// Whatever only routing nodes tell each other.
		[3, 1, 8],
		[7, 0, 0, 128, 0],
		[8, 5],
		[9, 1, 0, 6, 2, 0],
		[10, 4, 0],
	];
	for (const [type, ...rest] of nonsense) violates(() => decodeRoute(BigInt(type), body(rest)));
});

describe("DIAL", () => {
	test("layout", () => {
		expect(encodeDial({ path: "a/b" })).toEqual(bytes(9, 3, "a/b", 0, 0, 0, 0, 0));
		expect(encodeDial({ path: "a/b", identity: "i", protocol: "ssh" })).toEqual(
			bytes(13, 3, "a/b", 1, "i", 0, 0, 3, "ssh", 0),
		);
		const dial = decodeDial(body(3, "a/b", 1, "i", 0, 7, 1, 3, "ssh", 3, 3, "org", 0, 4, "user", 2, "al"));
		expect(dial).toEqual({
			path: "a/b",
			identity: "i",
			minted: false,
			node: true,
			protocol: "ssh",
			metadata: new Map([
				["org", ""],
				["user", "al"],
			]),
		});
		expect(decodeDial(body(3, "a/b", 0, 0, 0, 0, 0)).metadata).toBe("absent");
		expect(decodeDial(body(3, "a/b", 0, 0, 0, 0, 1)).metadata).toEqual(new Map());
		expect(encodeAnswer()).toEqual(bytes(0, 0));
		expect(encodeAnswer(3)).toEqual(bytes(1, 1, 3));
		expect(decodeAnswer(0n, body())).toEqual({});
		expect(decodeAnswer(1n, body(0xf0, 0xff, 0xff, 0xff, 0xff))).toEqual({ refused: 0xffff_ffff });
	});

	test("refuses nonsense", () => {
		const long = "x".repeat(257);
		for (const nonsense of [
			body(),
			body(1, "/", 0, 0, 0, 0, 0),
			body(0, 0, 1, 0, 0, 0),
			body(0, 1, "i", 2, 0, 0, 0),
			body(0, 0, 0, 7, 2, 0, 0),
			body(0, 0, 0, 7),
			body(0, 0, 0, 0, 0x81, 1, long, 0),
			body(0, 0x81, 1, long, 0, 0, 0, 0),
		])
			violates(() => decodeDial(nonsense));
		violates(() => decodeAnswer(0n, body(0)));
		violates(() => decodeAnswer(1n, body()));
		violates(() => decodeAnswer(1n, body(0xf1, 0, 0, 0, 0)));
		violates(() => decodeAnswer(1n, body(0, 0)));
		violates(() => decodeAnswer(2n, body()));
	});

	test("bad metadata spoils that dial alone", () => {
		const metadata = (...entries: Parameters<typeof bytes>): Dial["metadata"] =>
			decodeDial(body(0, 0, 0, 0, 0, ...entries)).metadata;
		const field = (value: string | number[]) => {
			const raw = typeof value === "string" ? text(value) : value;
			return [...new Encoder().blob(Uint8Array.from(raw)).finish()];
		};
		const many = (count: number) => [
			count + 1,
			...Array.from({ length: count }, (_, at) => [...field(`${at}`), 0]).flat(),
		];
		const big = (length: number) => [2, ...field("k"), ...field("v".repeat(length))];
		expect(metadata(many(64))).toBeInstanceOf(Map);
		expect(metadata(big(4095))).toBeInstanceOf(Map);
		for (const bad of [
			[],
			[3, 1, 107, 0],
			many(65),
			[2, 1, 107, 2, 118],
			[1, 0],
			[0, 0],
			big(4096),
			[3, ...field("k"), ...field("1"), ...field("k"), ...field("2")],
			[2, 0, ...field("v")],
			[2, ...field("k"), ...field("a\nb")],
			[2, ...field("k"), ...field([0xff])],
		])
			expect(metadata(bad)).toBe("invalid");
	});
});
