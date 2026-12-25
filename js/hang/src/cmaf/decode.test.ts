import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Time } from "@moq/net";
import { decodeDataSegment, decodeInitSegment, decodeSampleEntries, type InitSegment } from "./decode.ts";
import { ASC, aacInit, box, HVCC, hevcInit, videoInit, words } from "./init.test-util.ts";

// A scale-less track's timestamp, its group's key, which carries no time.
const UNTIMED = Time.Timestamp.unscaled(0n);

// Shared with moq-mux, which decodes the same fragments, so both readers resolve a sample's size,
// duration, and keyframe bit the same way.
const FIXTURES = join(
	dirname(fileURLToPath(import.meta.url)),
	"../../../../rs/moq-mux/src/container/fmp4/test_data/sample-defaults.json",
);

interface Fixture {
	name: string;
	init: string;
	fragment: string;
	samples: { timestamp: number; duration: number; keyframe: boolean; data: number[] }[];
}

const { cases }: { cases: Fixture[] } = JSON.parse(readFileSync(FIXTURES, "utf8"));

describe("CMAF sample defaults", () => {
	for (const fixture of cases) {
		test(fixture.name, () => {
			const init = decodeInitSegment(new Uint8Array(Buffer.from(fixture.init, "base64")));
			const samples = decodeDataSegment(new Uint8Array(Buffer.from(fixture.fragment, "base64")), init, UNTIMED);
			expect(
				samples.map(({ timestamp, duration, keyframe, data }) => ({
					timestamp,
					duration,
					keyframe,
					data: Array.from(data),
				})),
			).toEqual(fixture.samples);
		});
	}
});

const INIT: InitSegment = {
	timescale: 90_000,
	trackId: 1,
	kind: "video",
	defaultSampleDuration: 3_000,
	defaultSampleSize: 1,
	defaultSampleFlags: 0,
};

/** One traf holding `trun`, then an mdat of `data` bytes. */
function fragment(trun: Uint8Array, data: number): Uint8Array {
	const moof = box("moof", box("mfhd", words(0, 1)), box("traf", box("tfhd", words(0x02_0000, 1)), trun));
	const out = new Uint8Array(moof.byteLength + 8 + data);
	out.set(moof);
	out.set(box("mdat", new Uint8Array(data)), moof.byteLength);
	return out;
}

describe("CMAF untrusted counts and sizes", () => {
	test("a zero timescale is refused at initialization", () => {
		const init = new Uint8Array(Buffer.from(cases[0].init, "base64"));
		const type = Buffer.from(init).indexOf("mdhd");
		const payload = type + 4;
		const timescale = payload + 4 + (init[payload] === 1 ? 16 : 8);
		new DataView(init.buffer, init.byteOffset).setUint32(timescale, 0);
		expect(() => decodeInitSegment(init)).toThrow("mdhd timescale is zero");
	});

	test("a run without a sample table reads defaults until the mdat ends", () => {
		const valid = decodeDataSegment(fragment(box("trun", words(0, 3)), 3), INIT, UNTIMED);
		expect(valid.map((sample) => sample.duration)).toEqual([33_333, 33_333, 33_333]);

		// The largest count a u32 holds, over three bytes of media: refused before any sample.
		expect(() => decodeDataSegment(fragment(box("trun", words(0, 0xffff_ffff)), 3), INIT, UNTIMED)).toThrow(
			"trun declares 4294967295 samples of 1 bytes, past the 3 mdat bytes left",
		);
	});

	test("a sample table shorter than its count is refused before any sample", () => {
		// sample_size present: four bytes per entry, two entries for a declared million.
		const trun = box("trun", words(0x200, 1_000_000, 1, 1));
		expect(() => decodeDataSegment(fragment(trun, 2), INIT, UNTIMED)).toThrow(
			"trun declares 1000000 samples but its table holds 2",
		);
	});

	test("a box size that cannot advance or that overruns its parent is refused", () => {
		// size 1 with a 64-bit size of zero: no progress.
		const stalled = new Uint8Array([0, 0, 0, 1, ...new TextEncoder().encode("free"), 0, 0, 0, 0, 0, 0, 0, 0]);
		expect(() => decodeDataSegment(stalled, INIT, UNTIMED)).toThrow("Invalid free box size 0");
		// Smaller than its own header.
		expect(() => decodeDataSegment(words(4, 0x6672_6565), INIT, UNTIMED)).toThrow("Invalid free box size 4");
		// Larger than the bytes left.
		expect(() => decodeDataSegment(words(64, 0x6672_6565), INIT, UNTIMED)).toThrow("Invalid free box size 64");
		// A child overrunning its parent, though the input continues past it.
		const overrun = box("moof", words(16, 0x7472_6166));
		const mdat = box("mdat", new Uint8Array(32));
		expect(() => decodeDataSegment(new Uint8Array([...overrun, ...mdat]), INIT, UNTIMED)).toThrow(
			"Invalid traf box size 16",
		);
		expect(() => decodeInitSegment(stalled)).toThrow("Invalid free box size 0");
	});
});

describe("esds AudioSpecificConfig", () => {
	test.each([
		["no optional fields", 0x00, []],
		["streamDependenceFlag", 0x80, [0, 2]],
		["URL_Flag", 0x40, [3, 0x61, 0x62, 0x63]],
		["OCRstreamFlag", 0x20, [0, 3]],
		["every flag", 0xe0, [0, 2, 1, 0x61, 0, 3]],
	])("%s", (_, flags, optional) => {
		expect(Array.from(decodeInitSegment(aacInit(flags, optional)).description ?? [])).toEqual(ASC);
	});

	test("a truncated ES_Descriptor refuses the init segment", () => {
		// The URL claims more bytes than the descriptor holds.
		expect(() => decodeInitSegment(aacInit(0x40, [200]))).toThrow();
	});
});

describe("sample entries", () => {
	test("each track's entry is read with its codec configuration", () => {
		const [aac] = decodeSampleEntries(aacInit());
		expect(aac.type).toBe("mp4a");
		expect(Array.from(aac.config ?? [])).toEqual(ASC);

		// An audio track ahead of the video one, in one moov.
		const tracks = [aacInit(), hevcInit()].map((init) => init.subarray(8));
		const both = decodeSampleEntries(box("moov", ...tracks));
		expect(both.map((entry) => entry.type)).toEqual(["mp4a", "hvc1"]);
		expect(Array.from(both[1].config ?? [])).toEqual(HVCC);
	});

	test("a remainder too short for a box is padding, except after the counted sample entries", () => {
		const init = videoInit("dvh1");
		const pad = new Uint8Array(4);
		expect(decodeSampleEntries(new Uint8Array([...init, ...pad]))).toEqual([{ type: "dvh1" }]);
		// `stsd` ends the segment, so growing it and each container around it pads it alone.
		const tail = new Uint8Array([...init, ...pad]);
		const view = new DataView(tail.buffer);
		for (const type of ["moov", "trak", "mdia", "minf", "stbl", "stsd"]) {
			const at = Buffer.from(tail).indexOf(type) - 4;
			view.setUint32(at, view.getUint32(at) + pad.byteLength);
		}
		expect(() => decodeSampleEntries(tail)).toThrow("Trailing bytes in stsd box");
	});

	test("an entry this can't configure is listed by type", () => {
		expect(decodeSampleEntries(videoInit("dvh1"))).toEqual([{ type: "dvh1" }]);
	});

	test.each([
		["av01", "av1C", [0x81, 0, 0, 0], [0x82, 0, 0, 0]],
		["vp09", "vpcC", [1, 0, 0, 0, 0, 31, 0x80, 1, 1, 1, 0, 0], [0, 0, 0, 0, 0, 31, 0x80, 1, 1, 1, 0, 0]],
		["avc3", "avcC", [1, 0x42, 0, 0x1f, 0xff, 0xe1, 0, 1, 0x67, 0], [2, 0x42, 0, 0x1f, 0xff, 0xe0, 0]],
	])("%s refuses a missing, truncated, or newer %s", (type, name, valid, newer) => {
		const entry = (...config: Uint8Array[]) => decodeSampleEntries(videoInit(type, ...config));
		const config = (bytes: number[]) => box(name, new Uint8Array(bytes));
		// Four bytes of padding after the last box, as QuickTime muxers leave.
		expect(entry(config(valid), new Uint8Array(4))).toEqual([{ type, config: new Uint8Array(valid) }]);
		expect(() => entry()).toThrow(`No ${name} box found`);
		expect(() => entry(config(valid.slice(0, -1)))).toThrow(`Truncated ${name} box`);
		expect(() => entry(config(newer))).toThrow(`Unsupported ${name} version`);
	});

	test("bytes that are no init segment are refused", () => {
		expect(() => decodeSampleEntries(new TextEncoder().encode("not an init segment"))).toThrow();
		expect(() => decodeSampleEntries(new Uint8Array())).toThrow("No moov box found");
	});
});
