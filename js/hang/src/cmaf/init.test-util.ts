// Init segments built box by box, for tests that need a sample entry no recorded fixture holds.

/** A box of `type` around `parts`, with a 32-bit size. */
export function box(type: string, ...parts: Uint8Array[]): Uint8Array {
	const size = 8 + parts.reduce((sum, part) => sum + part.byteLength, 0);
	const out = new Uint8Array(size);
	new DataView(out.buffer).setUint32(0, size);
	out.set(new TextEncoder().encode(type), 4);
	let offset = 8;
	for (const part of parts) {
		out.set(part, offset);
		offset += part.byteLength;
	}
	return out;
}

/** Big-endian 32-bit words. */
export function words(...values: number[]): Uint8Array {
	const out = new Uint8Array(4 * values.length);
	for (const [i, value] of values.entries()) new DataView(out.buffer).setUint32(4 * i, value);
	return out;
}

/** A descriptor of `tag` around `payload`, with a one-byte size. */
const desc = (tag: number, ...payload: number[]) => [tag, payload.length, ...payload];

/** A moov holding one track of `handler` whose only sample entry is `entry`. */
function moov(handler: "soun" | "vide", entry: Uint8Array): Uint8Array {
	const stsd = box("stsd", words(0, 1), entry);
	const mdhd = box("mdhd", words(0, 0, 0, 48_000, 0, 0));
	const hdlr = box("hdlr", words(0, 0), new TextEncoder().encode(handler), words(0, 0, 0));
	const mdia = box("mdia", mdhd, hdlr, box("minf", box("stbl", stsd)));
	return box("moov", box("trak", mdia));
}

/** AAC-LC at 48 kHz, stereo: the AudioSpecificConfig {@link aacInit} carries. */
export const ASC = [0x11, 0x90];

/** An audio init segment whose mp4a entry carries an ES_Descriptor with `flags` and `optional` fields. */
export function aacInit(flags = 0, optional: number[] = []): Uint8Array {
	const config = desc(0x04, 0x40, 0x15, 0, 0, 0, ...new Array(8).fill(0), ...desc(0x05, ...ASC));
	const es = desc(0x03, 0, 1, flags, ...optional, ...config, ...desc(0x06, 2));
	const esds = box("esds", new Uint8Array([0, 0, 0, 0, ...es]));
	return moov("soun", box("mp4a", new Uint8Array(28), esds));
}

/** An HEVCDecoderConfigurationRecord for Main profile, level 3.1, with no parameter set arrays. */
export const HVCC = [
	0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5d, 0xf0, 0x00, 0xfc, 0xfd, 0xf8, 0xf8,
	0x00, 0x00, 0x0f, 0x00,
];

/** A video init segment whose hvc1 entry carries {@link HVCC}. */
export function hevcInit(): Uint8Array {
	return videoInit("hvc1", box("hvcC", new Uint8Array(HVCC)));
}

/** A video init segment whose sample entry of `type` holds the `children` boxes. */
export function videoInit(type: string, ...children: Uint8Array[]): Uint8Array {
	return moov("vide", box(type, new Uint8Array(78), ...children));
}
