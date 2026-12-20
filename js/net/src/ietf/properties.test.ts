import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { concat, encodeVarint, Reader, Writer } from "../stream.ts";
import { Timescale } from "../time.ts";
import { decode, encode, type Properties } from "./properties.ts";
import { type IetfVersion, Version, versionName } from "./version.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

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
test("every draft skips LOC's TIMESCALE (0x08) as an unknown property", async () => {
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
