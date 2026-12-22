// Property-based fuzzing of the binary parsers a subscriber runs on a publisher's bytes: CMAF
// init and data segments (box walking, esds descriptors), the AAC AudioSpecificConfig, Opus
// descriptions and packet TOCs, and the Legacy, CTS, raw, and LOC frame containers.
//
// Each parser either returns or throws an `Error` of its own. A `TypeError`, or a `RangeError` the
// engine raised in hang's code, means it read past a buffer or used a value it never checked. Bun
// cannot interrupt a synchronous property, so a hang stalls the run until its job times out.
// Inputs are arbitrary bytes and real fixtures with bytes set, sizes overwritten, and spans cut.
// `MOQ_HANG_FUZZ_SEED` and `MOQ_HANG_FUZZ_CASES` replay or widen a run, as Nightly does.

import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Duration } from "@moq/clock";
import { Time } from "@moq/net";
import * as fc from "fast-check";
import * as Aac from "./catalog/aac.ts";
import { AudioConfigSchema } from "./catalog/audio.ts";
import * as Opus from "./catalog/opus.ts";
import { decodeDataSegment, decodeInitSegment, type InitSegment } from "./cmaf/decode.ts";
import { ASC, aacInit, HVCC, hevcInit } from "./cmaf/init.test-util.ts";
import * as Cts from "./container/cts.ts";
import * as Legacy from "./container/legacy.ts";
import * as Loc from "./container/loc.ts";
import * as Raw from "./container/raw.ts";

function setting(name: string, fallback: number, min: number): number {
	const raw = process.env[name];
	if (raw !== undefined && !/^\d+$/.test(raw)) throw new Error(`${name} must be an integer`);
	const value = Number(raw ?? fallback);
	if (!Number.isInteger(value) || value < min || value > 0x7fffffff) {
		throw new Error(`${name} must be an integer between ${min} and 2147483647`);
	}
	return value;
}

const SEED = setting("MOQ_HANG_FUZZ_SEED", 0x68616e67, 0);
const CASES = setting("MOQ_HANG_FUZZ_CASES", 2_000, 1);
const OPTIONS = { seed: SEED, numRuns: CASES };
// Room for a wide Nightly run; the per-test timeout cannot stop a hung synchronous property.
const TIMEOUT = 3_600_000;

/**
 * Whether `error` is @moq/net refusing a varint or timestamp a `number` cannot hold, which it does
 * with a `RangeError` of its own: the first frame in a source file is its. An engine `RangeError`
 * (a `DataView` read past the end, a negative length) names a builtin first, then hang's code.
 */
function refusedByNet(error: RangeError): boolean {
	const frame = error.stack
		?.split("\n")
		.slice(1)
		.find((line) => !line.includes("(unknown"));
	return frame?.replaceAll("\\", "/").includes("/js/net/src/") ?? false;
}

/** Run `parse`, returning its result, or `undefined` if it refused the input with an `Error`. */
function structured<T>(parse: () => T): T | undefined {
	try {
		return parse();
	} catch (error) {
		const refused =
			error instanceof Error &&
			!(error instanceof TypeError) &&
			(!(error instanceof RangeError) || refusedByNet(error));
		if (!refused) throw new Error(`unstructured failure: ${error}`, { cause: error });
		return undefined;
	}
}

const ROOT = dirname(fileURLToPath(import.meta.url));
const base64 = (text: string) => new Uint8Array(Buffer.from(text, "base64"));

// The fragments the removed CMAF encoder wrote, and those moq-mux decodes too.
const cmaf: Record<string, string> = JSON.parse(readFileSync(join(ROOT, "cmaf/fixtures.json"), "utf8"));
const defaults: { cases: { init: string; fragment: string }[] } = JSON.parse(
	readFileSync(join(ROOT, "../../../rs/moq-mux/src/container/fmp4/test_data/sample-defaults.json"), "utf8"),
);
// Built entries add the esds and hvcC descriptions no recorded fixture holds.
const DESCRIBED = [aacInit(), aacInit(0xe0, [0, 2, 1, 0x61, 0, 3]), hevcInit()];
const INITS = [...[cmaf.videoInit, cmaf.audioInit, ...defaults.cases.map((c) => c.init)].map(base64), ...DESCRIBED];
const FRAGMENTS = [cmaf.key, cmaf.delta, cmaf.audio, ...defaults.cases.map((c) => c.fragment)].map(base64);

/** Where each ISO BMFF box nested in `bytes` starts and how long it is, wherever a payload parses as boxes. */
function spans(bytes: Uint8Array, start = 0, end = bytes.length, out: [number, number][] = []): [number, number][] {
	const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
	const children: [number, number][] = [];
	for (let at = start; at < end; ) {
		const size = at + 8 <= end ? view.getUint32(at) : 0;
		if (size < 8 || at + size > end) return out;
		children.push([at, size]);
		at += size;
	}
	for (const [at, size] of children) {
		out.push([at, size]);
		// A sample entry or full box starts its children past fields of its own, so try a few offsets.
		for (const skip of [8, 16, 36, 86]) spans(bytes, at + skip, at + size, out);
	}
	return out;
}

/**
 * `base` with up to eight edits: a byte set, a big-endian `u32` (a box size) written, a span cut,
 * or a nested box shortened with every box around it, so its parent still frames it.
 */
function mutated(base: Uint8Array): fc.Arbitrary<Uint8Array> {
	const edit = fc.tuple(fc.constantFrom("byte", "size", "cut", "shrink"), fc.nat(), fc.nat({ max: 0xffff_ffff }));
	return fc.array(edit, { maxLength: 8 }).map((edits) => {
		let bytes = Uint8Array.from(base);
		for (const [kind, at, value] of edits) {
			if (bytes.length === 0) break;
			const offset = at % bytes.length;
			if (kind === "byte") bytes[offset] = value & 0xff;
			else if (kind === "size" && offset + 4 <= bytes.length) new DataView(bytes.buffer).setUint32(offset, value);
			else if (kind === "cut") bytes = cut(bytes, offset, (value % 64) + 1);
			else if (kind === "shrink") {
				const boxes = spans(bytes);
				if (boxes.length === 0) continue;
				const [start, size] = boxes[at % boxes.length];
				const length = Math.min((value % 16) + 1, size - 8);
				const from = start + size - length;
				const view = new DataView(bytes.buffer);
				// Every box around the cut loses its length, so the frames above it stay whole.
				for (const [outer, outerSize] of boxes) {
					if (outer <= start && outer + outerSize >= start + size) view.setUint32(outer, outerSize - length);
				}
				bytes = cut(bytes, from, length);
			}
		}
		return bytes;
	});
}

/** `bytes` without the `length` bytes at `offset`. */
function cut(bytes: Uint8Array, offset: number, length: number): Uint8Array<ArrayBuffer> {
	return Uint8Array.from([...bytes.subarray(0, offset), ...bytes.subarray(offset + length)]);
}

/** Arbitrary bytes, or one of `fixtures` mutated. */
function input(fixtures: Uint8Array[]): fc.Arbitrary<Uint8Array> {
	const any = fc.uint8Array({ maxLength: 256 });
	if (fixtures.length === 0) return any;
	return fc.oneof(any, fc.constantFrom(...fixtures).chain(mutated));
}

/** A moq-net timestamp: timed at one of a few scales, or a scale-less track's group key. */
const timestamp = fc.oneof(
	fc
		.tuple(fc.maxSafeNat(), fc.constantFrom(1, 1_000, 90_000, 1_000_000, 0xffff_ffff))
		.map(([value, scale]) => new Time.Timestamp(value, Time.Timescale(scale))),
	fc.maxSafeNat().map((key) => Time.Timestamp.unscaled(key)),
);

test("the unmodified init fixtures carry avcC, esds, and hvcC descriptions", () => {
	const description = (init: Uint8Array) => Array.from(decodeInitSegment(init).description ?? []);
	expect(description(base64(cmaf.videoInit))[0]).toBe(1);
	expect(DESCRIBED.map(description)).toEqual([ASC, ASC, HVCC]);
});

test(
	"CMAF init segments parse or fail cleanly",
	async () => {
		await fc.assert(
			fc.property(input(INITS), (init) => {
				const parsed = structured(() => decodeInitSegment(init));
				if (parsed) expect(parsed.timescale).toBeGreaterThan(0);
			}),
			OPTIONS,
		);
	},
	TIMEOUT,
);

test(
	"CMAF data segments parse or fail cleanly",
	async () => {
		const inits: InitSegment[] = INITS.map((init) => decodeInitSegment(init));
		await fc.assert(
			fc.property(fc.constantFrom(...inits), input(FRAGMENTS), timestamp, (init, fragment, at) => {
				const samples = structured(() => decodeDataSegment(fragment, init, at)) ?? [];
				// Every sample is a slice of the mdat, so together they never outgrow the fragment.
				const total = samples.reduce((sum, sample) => sum + sample.data.byteLength, 0);
				expect(total).toBeLessThanOrEqual(fragment.byteLength);
			}),
			OPTIONS,
		);
	},
	TIMEOUT,
);

test(
	"AAC AudioSpecificConfigs parse or report nothing",
	async () => {
		const configs = [
			Aac.audioSpecificConfig(48_000, 2),
			Aac.audioSpecificConfig(44_100, 1),
			Uint8Array.of(0x2b, 0x92, 0x08, 0x00),
		];
		await fc.assert(
			fc.property(input(configs), (asc) => {
				const config = Aac.parseConfig(asc);
				if (!config) return;
				expect(config.sampleRate).toBeGreaterThan(0);
				expect(config.coreSampleRate).toBeGreaterThan(0);
				expect(config.numberOfChannels).toBeGreaterThan(0);
			}),
			OPTIONS,
		);
	},
	TIMEOUT,
);

test(
	"Opus descriptions and packets parse or fail cleanly",
	async () => {
		const head = Uint8Array.from([
			...new TextEncoder().encode("OpusHead"),
			1,
			2,
			0x38,
			0x01,
			0x80,
			0xbb,
			0,
			0,
			0,
			0,
			0,
		]);
		await fc.assert(
			fc.property(input([head, head.subarray(8)]), (description) => {
				structured(() => Opus.preSkip(description));
				const channels = structured(() => Opus.channelCount(description));
				if (channels !== undefined) expect(Number.isInteger(channels)).toBe(true);
				const dops = structured(() => Opus.toDOps(description));
				// A converted description is a dOps payload, which converts to itself.
				if (dops) expect(Opus.toDOps(dops)).toEqual(dops);

				const samples = Opus.packetSamples(description);
				if (samples !== undefined) {
					expect(samples % 120).toBe(0);
					expect(samples).toBeGreaterThan(0);
					expect(samples).toBeLessThanOrEqual(5_760);
				}
			}),
			OPTIONS,
		);
	},
	TIMEOUT,
);

test(
	"Legacy, CTS, and raw frames decode or fail cleanly",
	async () => {
		// Audio formats read each packet's duration from its codec: Opus from the packet's TOC,
		// AAC from its AudioSpecificConfig.
		const opus = AudioConfigSchema.parse({ codec: "opus", sampleRate: 48_000, numberOfChannels: 2 });
		const aac = AudioConfigSchema.parse({
			codec: "mp4a.40.2",
			sampleRate: 48_000,
			numberOfChannels: 2,
			description: "1190",
		});
		const formats = [
			new Legacy.Format("video"),
			new Legacy.Format("data"),
			new Legacy.Format(opus),
			new Cts.Format("video"),
			new Cts.Format(aac),
			new Raw.Format(opus),
		];
		const frames = [Legacy.encodeFrame(Uint8Array.of(0xfc, 0xff, 0xfe), Duration.micros(33_333))];
		await fc.assert(
			fc.property(fc.constantFrom(...formats), input(frames), timestamp, (format, frame, at) => {
				const decoded = structured(() => format.decode(frame, at)) ?? [];
				for (const out of decoded) expect(out.payload.byteLength).toBeLessThanOrEqual(frame.byteLength);
			}),
			OPTIONS,
		);
	},
	TIMEOUT,
);

test(
	"LOC frames decode or fail cleanly, and round-trip",
	async () => {
		const frames = [
			Loc.encode({ timestamp: 0, payload: Uint8Array.of(1, 2, 3) }),
			Loc.encode({ timestamp: 12_345, timescale: Time.Timescale(90_000), payload: Uint8Array.of(4) }),
			// A draft-03 timestamp, and a skipped Video Config before a timestamp.
			Uint8Array.of(2, 0x06, 7, 0x78),
			Uint8Array.of(6, 0x0d, 2, 0xaa, 0xbb, 3, 1, 0x78),
		];
		await fc.assert(
			fc.property(input(frames), (frame) => {
				const decoded = structured(() => Loc.decode(frame));
				if (!decoded) return;
				// A frame that decodes encodes to one that decodes the same.
				const again = Loc.decode(Loc.encode(decoded));
				expect(again.timestamp).toBe(decoded.timestamp);
				expect(again.timescale).toBe(decoded.timescale);
				expect(again.payload).toEqual(decoded.payload);
				structured(() => new Loc.Format("audio").decode(frame));
			}),
			OPTIONS,
		);
	},
	TIMEOUT,
);
