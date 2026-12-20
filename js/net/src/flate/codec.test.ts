import { expect, spyOn, test } from "bun:test";
import { constants, createDeflateRaw, inflateRawSync } from "node:zlib";
import { Deflate, type DeflateOptions, deflateRaw, Inflate, Z_SYNC_FLUSH } from "pako";
import { StreamCode } from "../error.ts";
import { Decoder } from "./decoder.ts";
import { Encoder } from "./encoder.ts";

const text = new TextEncoder();
const SYNC_FLUSH_TAIL = new Uint8Array([0x00, 0x00, 0xff, 0xff]);

test("group slices preserve a shared window across empty and nonempty frames", () => {
	const frames = ["the quick brown fox", "", "the quick brown dog", "the lazy fox"];
	const encoder = new Encoder();
	const decoder = new Decoder();
	for (const frame of frames.map((value) => text.encode(value))) {
		expect(decoder.frame(encoder.frame(frame), frame.length)).toEqual(frame);
	}
});

test("a retained frame owns only its payload, across later pushes", () => {
	const encoder = new Encoder();
	const decoder = new Decoder();
	const first = decoder.frame(encoder.frame(text.encode("first")), 5);
	decoder.frame(encoder.frame(new Uint8Array(20_000)), 20_000);
	expect(first).toEqual(text.encode("first"));
	expect(first.buffer.byteLength).toBe(first.length);
});

test("each declared size is exact, including an empty slice", () => {
	const slice = new Encoder().frame(new Uint8Array(1024));
	for (const size of [512, 2048]) {
		expect(() => new Decoder().frame(slice, size)).toThrow(expect.objectContaining({ code: StreamCode.WrongSize }));
	}
	expect(() => new Decoder().frame(new Uint8Array(), 1)).toThrow(/declared size/);
});

test("a bomb stops inflating at the declaration plus one scratch chunk", () => {
	const slice = new Encoder().frame(new Uint8Array(1024 * 1024));
	const push = Inflate.prototype.push;
	let output = 0;
	const pushing = spyOn(Inflate.prototype, "push").mockImplementation(function (this: Inflate, ...args) {
		const onData = this.onData;
		this.onData = (chunk) => {
			output += chunk.length;
			onData.call(this, chunk);
		};
		try {
			return push.apply(this, args);
		} finally {
			this.onData = onData;
		}
	});
	try {
		expect(() => new Decoder().frame(slice, 1)).toThrow(/exceeds/);
		expect(output).toBe(4096);
	} finally {
		pushing.mockRestore();
	}
});

test("final blocks, malformed input, and a decoder already failed are refused", () => {
	const frame = text.encode("final");
	expect(() => new Decoder().frame(deflateRaw(frame), frame.length)).toThrow(/ended/);
	expect(() => new Decoder().frame(deflateRaw(frame, { level: 0 }), frame.length)).toThrow(/ended/);
	const decoder = new Decoder();
	expect(() => decoder.frame(new Uint8Array(64).fill(0xff), 64)).toThrow();
	expect(() => decoder.frame(new Uint8Array(), 0)).toThrow(/already failed/);
});

test("incompressible input stays within the worst-case bound, across stored-block boundaries", () => {
	for (const level of [0, 1, 6, 9]) {
		const encoder = new Encoder({ level });
		for (const size of [1, 2, 4095, 4096, 8192, 8193, 16384, 16385, 24577, 65536, 98305, 100_003, 300_000]) {
			const payload = crypto.getRandomValues(new Uint8Array(size));
			expect(encoder.frame(payload).length).toBeLessThanOrEqual(Encoder.bound(size));
		}
	}
});

// The JSON snapshot and deltas a compressed track carries, then every flush alignment.
function corpus(): Uint8Array[][] {
	const users = Array.from({ length: 40 }, (_, id) => ({ id, name: `user-${id}`, online: id % 3 === 0 }));
	const deltas = Array.from({ length: 200 }, (_, i) =>
		text.encode(JSON.stringify([{ op: "replace", path: `/users/${i % 40}/online`, value: i % 2 === 0 }])),
	);
	const runs = Array.from({ length: 300 }, (_, i) => [new Uint8Array(i + 1).fill(0x61), text.encode("x")]);
	return [[text.encode(JSON.stringify({ users })), ...deltas], ...runs];
}

// A codec can round-trip its own corrupt output: fflate 0.8.3's sync flush misaligned its marker
// (https://github.com/101arrowz/fflate/pull/286) yet passed self-tests, and only zlib caught it.
test("zlib inflates every slice the encoder emits", () => {
	for (const level of [1, 6, 9]) {
		for (const frames of corpus()) {
			const encoder = new Encoder({ level });
			const stream: Uint8Array[] = [];
			for (const frame of frames) if (frame.length > 0) stream.push(encoder.frame(frame), SYNC_FLUSH_TAIL);
			const inflated = inflateRawSync(Buffer.concat(stream), { finishFlush: constants.Z_SYNC_FLUSH });
			expect(new Uint8Array(inflated)).toEqual(new Uint8Array(Buffer.concat(frames)));
		}
	}
});

// The slices zlib emits with a sync flush per frame, marker stripped, as the Rust encoder sends.
async function zlibSlices(frames: Uint8Array[]): Promise<Uint8Array[]> {
	const deflate = createDeflateRaw();
	const chunks: Buffer[] = [];
	deflate.on("data", (chunk: Buffer) => chunks.push(chunk));
	const slices: Uint8Array[] = [];
	for (const frame of frames) {
		if (frame.length === 0) {
			slices.push(frame);
			continue;
		}
		deflate.write(frame);
		await new Promise<void>((resolve) => deflate.flush(constants.Z_SYNC_FLUSH, () => resolve()));
		const out = Buffer.concat(chunks.splice(0));
		expect(new Uint8Array(out.subarray(-4))).toEqual(SYNC_FLUSH_TAIL);
		slices.push(new Uint8Array(out.subarray(0, -4)));
	}
	deflate.close();
	return slices;
}

test("the decoder inflates zlib's slices, sharing one window", async () => {
	const incompressible = crypto.getRandomValues(new Uint8Array(200_000));
	for (const frames of [...corpus().slice(0, 20), [incompressible, new Uint8Array(), incompressible]]) {
		const decoder = new Decoder();
		const slices = await zlibSlices(frames);
		for (const [i, frame] of frames.entries()) expect(decoder.frame(slices[i], frame.length)).toEqual(frame);
	}
});

test("any zlib setting stays within the bound, and its slices decode", () => {
	// memLevel 1 falls back to 127-byte stored blocks, past the default-settings deflateBound.
	const settings: DeflateOptions[] = [
		{ level: 1, memLevel: 1, windowBits: 9 },
		{ level: 9, memLevel: 1, windowBits: 15 },
		{ level: 1, memLevel: 2, windowBits: 9 },
		{ level: 0, memLevel: 1, windowBits: 9 },
	];
	for (const options of settings) {
		const deflate = new Deflate({ ...options, raw: true });
		let chunks: Uint8Array[] = [];
		deflate.onData = (chunk) => chunks.push(chunk as Uint8Array);
		const decoder = new Decoder();
		for (const size of [1, 127, 128, 4096, 16385, 100_003]) {
			for (const payload of [crypto.getRandomValues(new Uint8Array(size)), new Uint8Array(size).fill(7)]) {
				chunks = [];
				deflate.push(payload, Z_SYNC_FLUSH);
				const flushed = new Uint8Array(chunks.reduce((sum, chunk) => sum + chunk.length, 0));
				let offset = 0;
				for (const chunk of chunks) {
					flushed.set(chunk, offset);
					offset += chunk.length;
				}
				const slice = flushed.subarray(0, flushed.length - 4);
				expect(slice.length).toBeLessThanOrEqual(Encoder.bound(size));
				expect(decoder.frame(slice, size)).toEqual(payload);
			}
		}
	}
});
