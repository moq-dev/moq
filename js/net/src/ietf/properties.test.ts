import { expect, test } from "bun:test";
import { StreamCode, Stream as StreamError } from "../error.ts";
import { concat, encodeVarint, Reader, Writer } from "../stream.ts";
import { Timescale } from "../time.ts";
import {
	type Described,
	decode,
	encode,
	forwarded,
	MAX_FORWARDED,
	type Properties,
	type Property,
	refused,
	UnsupportedExtension,
} from "./properties.ts";
import { type IetfVersion, Version, versionName } from "./version.ts";

const VERSIONS = Object.values(Version) as IetfVersion[];

async function encoded(properties: Properties, version: IetfVersion): Promise<Uint8Array> {
	const written: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream({ write: (chunk) => void written.push(new Uint8Array(chunk)) }),
		version,
	);
	await encode(writer, properties);
	writer.close();
	await writer.closed;
	return concat(written);
}

const parse = (bytes: Uint8Array, version: IetfVersion) => decode(new Reader(undefined, bytes, version));

// Every draft carries the timescale as ID_TIMESCALE, so a track's Object IDs mean the same on every hop.
test("every draft writes and reads the timescale as ID_TIMESCALE (0x40B70)", async () => {
	for (const version of VERSIONS) {
		const varint = (v: number | bigint) => encodeVarint(v, version);
		const bytes = await encoded({ timescale: Timescale(90000) }, version);
		expect(bytes, versionName(version)).toEqual(concat([varint(0x40b70), varint(90000)]));
		expect((await parse(bytes, version)).timescale, versionName(version)).toBe(Timescale(90000));
	}
});

// 0x08 is LOC's TIMESCALE, which a relay forwards untouched and which never times the track.
test("every draft keeps LOC's TIMESCALE (0x08) as an unknown property", async () => {
	for (const version of VERSIONS) {
		const varint = (v: number | bigint) => encodeVarint(v, version);
		const loc = concat([varint(0x08), varint(1000)]);
		expect((await parse(loc, version)).timescale, versionName(version)).toBeUndefined();
		// Alongside ID_TIMESCALE (delta-encoded after it), only ID_TIMESCALE times the track.
		const both = concat([loc, varint(0x40b70 - 0x08), varint(48000)]);
		expect((await parse(both, version)).timescale, versionName(version)).toBe(Timescale(48000));
	}
});

/** ID_TIMESCALE sealed in Immutable Properties picks the timestamp Object ID scheme, as a mutable one does. */
test("a sealed ID_TIMESCALE is read on every draft, and a second copy is malformed", async () => {
	for (const version of VERSIONS) {
		const varint = (v: number | bigint) => encodeVarint(v, version);
		const block = concat([varint(0x40b70), varint(1000)]);
		const sealed = concat([varint(0x0b), varint(block.byteLength), block]);

		expect((await parse(sealed, version)).timescale, versionName(version)).toBe(Timescale(1000));
		// Delta-encoded: ID_TIMESCALE (0x40B70) after the block (0x0b).
		const twice = concat([sealed, varint(0x40b70 - 0x0b), varint(1000)]);
		await expect(parse(twice, version)).rejects.toThrow("repeated property");
		// A second block, even sealing other keys, and a nested block are malformed too.
		const priority = concat([varint(0x0e), varint(1)]);
		const other = concat([varint(0), varint(priority.byteLength), priority]);
		await expect(parse(concat([sealed, other]), version)).rejects.toThrow("repeated property");
		const nested = concat([varint(0x0b), varint(sealed.byteLength), sealed]);
		await expect(parse(nested, version)).rejects.toThrow("nested Immutable Properties");
	}
});

// What this package does not act on is kept as sent and written back byte for byte beside what it
// restates: LOC's TIMESCALE (0x08), any odd key's bytes, and the Immutable Properties block, whose
// sealed keys are not restated in the mutable list. Mirrors the Rust `unknown_properties_round_trip`.
test("unknown Track Properties round-trip on every draft", async () => {
	for (const version of VERSIONS) {
		const varint = (v: number | bigint) => encodeVarint(v, version);
		const block = concat([varint(0x0e), varint(5)]);
		const sent = concat([
			varint(0x08),
			varint(90000),
			// 0x0b, sealing a publisher priority of 5.
			varint(0x0b - 0x08),
			varint(block.byteLength),
			block,
			// An odd key's bytes.
			varint(0x41 - 0x0b),
			varint(2),
			new Uint8Array([7, 9]),
			varint(0x40b70 - 0x41),
			varint(1000),
		]);
		const read = await parse(sent, version);
		expect(read.timescale, versionName(version)).toBe(Timescale(1000));
		expect(read.priority, versionName(version)).toBe(5);
		expect(
			read.unknown?.map((property) => property.id),
			versionName(version),
		).toEqual([0x08n, 0x0bn, 0x41n]);
		// Restated from what was read: the sealed priority travels in its block alone.
		expect(await encoded(read, version), versionName(version)).toEqual(sent);
	}
});

test("a message with more than 64 Track Properties is malformed", async () => {
	const version = Version.DRAFT_22;
	const varint = (v: number | bigint) => encodeVarint(v, version);
	const pairs = (count: number) =>
		concat(Array.from({ length: count }, (_, i) => [varint(i ? 2 : 0x40), varint(1)]).flat());
	expect((await parse(pairs(64), version)).unknown?.length).toBe(64);
	await expect(parse(pairs(65), version)).rejects.toThrow("too many Track Properties");
});

// Ingress refuses a track it could not process or forward faithfully, as Rust's `refused` does.
test("ingress refuses what no hop may carry", () => {
	const [d18, d22] = [Version.DRAFT_18, Version.DRAFT_22];
	const info = (...properties: Property[]): Described => ({
		timescale: Timescale(1000),
		priority: -1,
		ietf: d22,
		properties,
	});
	const verdict = (properties: Properties, described = info(...(properties.unknown ?? []))) =>
		refused(properties, described);
	const notSupported = (err: Error | undefined) => {
		expect(err).toBeInstanceOf(StreamError);
		expect(err).not.toBeInstanceOf(UnsupportedExtension);
		expect((err as StreamError).code).toBe(StreamCode.NotSupported);
	};
	const varint = (v: number | bigint) => encodeVarint(v, d22);
	const block = (...pairs: [number, number][]): Property => ({
		id: 0x0bn,
		value: concat(pairs.flatMap(([delta, value]) => [varint(delta), varint(value)])),
	});
	const loc: Property = { id: 0x08n, value: 90000n };

	expect(verdict({ unknown: [loc] })).toBeUndefined();
	// Compression is never negotiated here.
	expect(verdict({ compress: true })).toBeInstanceOf(UnsupportedExtension);
	// Mandatory, mutable or sealed.
	expect(verdict({ unknown: [{ id: 0x4000n, value: 1n }] })).toBeInstanceOf(UnsupportedExtension);
	expect(verdict({ unknown: [block([0x4000, 1])] })).toBeInstanceOf(UnsupportedExtension);
	// A sealed value the hop restates the same is fine; another value contradicts the track.
	expect(verdict({ unknown: [block([0x0e, 128])] })).toBeUndefined();
	notSupported(verdict({ unknown: [block([0x0e, 7])] }));
	notSupported(verdict({ unknown: [block([0x40b70, 90000])] }));
	// Advisory: the hop serves its own order and cache lifetime, and ignores NEW_GROUP_REQUEST.
	expect(verdict({ unknown: [block([0x04, 10], [0x22 - 0x04, 1])] })).toBeUndefined();
	expect(verdict({ unknown: [block([0x30, 1])] })).toBeUndefined();
	// No more than leaves room for the restated ones.
	const many = (count: number) =>
		Array.from({ length: count }, (_, i) => ({ id: 0x40n + 2n * BigInt(i), value: 1n }));
	expect(verdict({ unknown: many(MAX_FORWARDED) })).toBeUndefined();
	notSupported(verdict({ unknown: many(MAX_FORWARDED + 1) }));
	// Nor more than one moq-lite message carries beside the draft's Version.
	const bytes = (length: number): Property => ({ id: 0x09n, value: new Uint8Array(length) });
	expect(verdict({ unknown: [bytes(65_000)] })).toBeUndefined();
	notSupported(verdict({ unknown: [bytes(65_530)] }));
	expect(verdict({ unknown: [loc] }, { ...info(loc), ietf: d18 })).toBeUndefined();
});

// 0x06 means something else between draft-18 and later drafts, as in Rust's `track_properties`.
test("egress drops a mutable 0x06 across draft-18 and refuses a sealed one or a sealed DYNAMIC_GROUPS", () => {
	const [d18, d22] = [Version.DRAFT_18, Version.DRAFT_22];
	const loc: Property = { id: 0x08n, value: 90000n };
	const six: Property = { id: 0x06n, value: 3n };
	const sealed: Property = { id: 0x0bn, value: concat([encodeVarint(0x06, d18), encodeVarint(3, d18)]) };
	expect(forwarded([six, loc], d22, d22)).toEqual([six, loc]);
	expect(forwarded([six, loc], d18, d22)).toEqual([loc]);
	expect(forwarded([six, loc], d22, d18)).toEqual([loc]);
	expect(forwarded([sealed], d18, d18)).toEqual([sealed]);
	// A sealed DYNAMIC_GROUPS=1 promises refreshes this hop cannot relay, on any pair of drafts.
	const dynamic = (value: number): Property => ({
		id: 0x0bn,
		value: concat([encodeVarint(0x30, d22), encodeVarint(value, d22)]),
	});
	expect(forwarded([dynamic(0)], d22, d22)).toEqual([dynamic(0)]);
	expect(() => forwarded([dynamic(1)], d22, d22)).toThrow("DYNAMIC_GROUPS");
	try {
		forwarded([sealed], d18, d22);
		throw new Error("not refused");
	} catch (err) {
		expect((err as StreamError).code).toBe(StreamCode.NotSupported);
	}
});

// Each understood property holds one valid value across the mutable and sealed lists, as Rust's `known`.
test("understood properties are validated and held once", async () => {
	const version = Version.DRAFT_22;
	const varint = (v: number | bigint) => encodeVarint(v, version);
	const pair = (id: number, value: number) => [varint(id), varint(value)];
	const sealed = (...pairs: Uint8Array[]) => {
		const body = concat(pairs);
		return [varint(0x0b), varint(body.byteLength), body];
	};
	expect((await parse(concat(pair(0x30, 1)), version)).dynamicGroups).toBe(true);
	expect((await parse(concat(pair(0x30, 0)), version)).dynamicGroups).toBe(false);
	await expect(parse(concat(pair(0x30, 2)), version)).rejects.toThrow("invalid dynamic groups");
	expect((await parse(concat(pair(0x40b6c, 1)), version)).compress).toBe(true);
	await expect(parse(concat(pair(0x40b6c, 0)), version)).rejects.toThrow("unknown compression");
	// Once, whether mutable or sealed: the delta to 0x30 inside the block restarts from 0.
	await expect(parse(concat([...sealed(...pair(0x30, 0), ...pair(0, 0))]), version)).rejects.toThrow(
		"repeated property",
	);
	await expect(parse(concat([...sealed(...pair(0x40b6c, 1)), ...pair(0x40b6c - 0x0b, 1)]), version)).rejects.toThrow(
		"repeated property",
	);
	// An odd value is bounded before it is read.
	await expect(parse(concat([varint(0x09), varint(0x10000)]), version)).rejects.toThrow("too long");
});
