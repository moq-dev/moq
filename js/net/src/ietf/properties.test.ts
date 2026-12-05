import { expect, test } from "bun:test";
import { StreamCode, Stream as StreamError } from "../error.ts";
import { concat, encodeVarint, Reader, Writer } from "../stream.ts";
import { Timescale } from "../time.ts";
import { decode, encode, forwarded, MAX_FORWARDED, type Properties, type Property } from "./properties.ts";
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

// A hop forwards what it does not understand unless it cannot do so faithfully, refusing the track as
// Rust does. Mirrors the Rust `TrackProperties::refused` and `track_properties` egress cases.
test("forwarding refuses what no hop may carry", () => {
	const restated: Properties = { timescale: Timescale(1000), priority: 128 };
	const notSupported = (run: () => unknown) => {
		try {
			run();
		} catch (err) {
			expect(err).toBeInstanceOf(StreamError);
			expect((err as StreamError).code).toBe(StreamCode.NotSupported);
			return;
		}
		throw new Error("not refused");
	};
	const varint = (v: number | bigint) => encodeVarint(v, Version.DRAFT_22);
	const block = (...pairs: [number, number][]): Property => ({
		id: 0x0bn,
		value: concat(pairs.flatMap(([delta, value]) => [varint(delta), varint(value)])),
	});
	const loc: Property = { id: 0x08n, value: 90000n };
	const [d18, d22] = [Version.DRAFT_18, Version.DRAFT_22];

	expect(forwarded([loc], d22, d18, restated)).toEqual([loc]);
	// A sealed value the hop restates the same is fine; another value contradicts the track.
	expect(forwarded([block([0x0e, 128])], d22, d22, restated)).toHaveLength(1);
	notSupported(() => forwarded([block([0x0e, 7])], d22, d22, restated));
	notSupported(() => forwarded([block([0x40b70, 90000])], d22, d22, restated));
	notSupported(() => forwarded([block([0x30, 1])], d22, d22, restated));
	// Advisory: the hop serves its own order and cache lifetime.
	expect(forwarded([block([0x04, 10], [0x22 - 0x04, 1])], d22, d22, restated)).toHaveLength(1);
	// Mandatory, mutable or sealed.
	notSupported(() => forwarded([{ id: 0x4000n, value: 1n }], d22, d22, restated));
	notSupported(() => forwarded([block([0x4000, 1])], d22, d22, restated));
	// No more than leaves room for the restated ones.
	const many = (count: number) =>
		Array.from({ length: count }, (_, i) => ({ id: 0x40n + 2n * BigInt(i), value: 1n }));
	expect(forwarded(many(MAX_FORWARDED), d22, d22, restated)).toHaveLength(MAX_FORWARDED);
	notSupported(() => forwarded(many(MAX_FORWARDED + 1), d22, d22, restated));
	// 0x06 means something else between draft-18 and later drafts: dropped mutable, refused sealed.
	const six: Property = { id: 0x06n, value: 3n };
	expect(forwarded([six, loc], d22, d22, restated)).toEqual([six, loc]);
	expect(forwarded([six, loc], d18, d22, restated)).toEqual([loc]);
	expect(forwarded([six, loc], d22, d18, restated)).toEqual([loc]);
	notSupported(() => forwarded([block([0x06, 3])], d18, d22, restated));
});
