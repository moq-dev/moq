/**
 * MP4 decoding utilities for parsing fMP4 init and data segments.
 * Used by WebCodecs to extract raw frames from CMAF container.
 */

import type { Time } from "@moq/net";

/**
 * One ISO BMFF box: its four-character type and its payload, a view into the input.
 */
interface Box {
	type: string;
	/** Where the box starts in the data it was read from. */
	offset: number;
	payload: Uint8Array;
}

/**
 * The boxes `data` holds back to back, each checked to fit inside it, so a declared size can
 * neither stall the walk nor reach past its parent. A remainder too short for a box header is
 * padding, which some muxers leave after a sample entry's boxes and `moq-mux` skips in any container.
 */
function boxes(data: Uint8Array): Box[] {
	const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
	const result: Box[] = [];
	let offset = 0;
	while (data.byteLength - offset >= 8) {
		const remaining = data.byteLength - offset;
		const type = String.fromCharCode(...data.subarray(offset + 4, offset + 8));
		let header = 8;
		let size = view.getUint32(offset);
		if (size === 1) {
			if (remaining < 16) throw new Error(`Truncated ${type} box header`);
			const large = view.getBigUint64(offset + 8);
			if (large > BigInt(remaining)) throw new Error(`${type} box size ${large} exceeds its ${remaining} bytes`);
			size = Number(large);
			header = 16;
		} else if (size === 0) {
			// Extends to the end of its parent.
			size = remaining;
		}
		if (type === "uuid") header += 16;
		if (size < header || size > remaining) {
			throw new Error(`Invalid ${type} box size ${size}: ${remaining} bytes left, header ${header}`);
		}
		result.push({ type, offset, payload: data.subarray(offset + header, offset + size) });
		offset += size;
	}
	return result;
}

/** The first box of `type` among `list`. */
function child(list: Box[], type: string): Box | undefined {
	return list.find((box) => box.type === type);
}

/** The first box of `type` among `list`, or an error naming where it was missing. */
function required(list: Box[], type: string, where: string): Box {
	const box = child(list, type);
	if (!box) throw new Error(`No ${type} box found in ${where}`);
	return box;
}

/** Reads a box payload front to back, refusing to read past its end. */
class Reader {
	readonly type: string;
	readonly #view: DataView;
	readonly #length: number;
	#offset = 0;

	constructor(payload: Uint8Array, type: string) {
		this.type = type;
		this.#view = new DataView(payload.buffer, payload.byteOffset, payload.byteLength);
		this.#length = payload.byteLength;
	}

	get remaining(): number {
		return this.#length - this.#offset;
	}

	#take(bytes: number): number {
		if (bytes > this.remaining) throw new Error(`Truncated ${this.type} box`);
		const at = this.#offset;
		this.#offset += bytes;
		return at;
	}

	skip(bytes: number): void {
		this.#take(bytes);
	}

	u8(): number {
		return this.#view.getUint8(this.#take(1));
	}

	u16(): number {
		return this.#view.getUint16(this.#take(2));
	}

	u24(): number {
		const at = this.#take(3);
		return (this.#view.getUint8(at) << 16) | this.#view.getUint16(at + 1);
	}

	u32(): number {
		return this.#view.getUint32(this.#take(4));
	}

	i32(): number {
		return this.#view.getInt32(this.#take(4));
	}

	u64(): number {
		const value = this.#view.getBigUint64(this.#take(8));
		if (value > BigInt(Number.MAX_SAFE_INTEGER)) throw new Error(`${this.type} value ${value} exceeds 2^53`);
		return Number(value);
	}

	/** The version and flags of a full box. */
	full(): { version: number; flags: number } {
		return { version: this.u8(), flags: this.u24() };
	}
}

/**
 * The sample entries whose codec configuration this decoder extracts: how many bytes the
 * Visual/AudioSampleEntry fields take before the child boxes, and the child holding the configuration.
 */
const SAMPLE_ENTRIES: ReadonlyMap<string, { fields: number; config: string }> = new Map([
	["avc1", { fields: 78, config: "avcC" }],
	["avc3", { fields: 78, config: "avcC" }],
	["hvc1", { fields: 78, config: "hvcC" }],
	["hev1", { fields: 78, config: "hvcC" }],
	["av01", { fields: 78, config: "av1C" }],
	["vp08", { fields: 78, config: "vpcC" }],
	["vp09", { fields: 78, config: "vpcC" }],
	["mp4a", { fields: 28, config: "esds" }],
	["Opus", { fields: 28, config: "dOps" }],
]);

/**
 * Result of parsing an init segment.
 */
export interface InitSegment {
	/** Codec-specific description (avcC, hvcC, esds, dOps, etc.) */
	description?: Uint8Array;
	/** Time units per second */
	timescale: number;
	/** Track ID from the init segment */
	trackId: number;
	/** Whether the track carries audio or video. */
	kind: "audio" | "video";
	/** Default sample duration from moov/mvex/trex, used when not overridden in tfhd/trun. */
	defaultSampleDuration: number;
	/** Default sample size from moov/mvex/trex, used when not overridden in tfhd/trun. */
	defaultSampleSize: number;
	/**
	 * Default sample flags from moov/mvex/trex, used when not overridden in tfhd/trun.
	 *
	 * Some encoders (notably gstreamer/ffmpeg passthrough) only set sample flags
	 * in trex, leaving tfhd defaults and per-sample trun flags zero. Without this
	 * fallback every sample would appear as a sync sample.
	 */
	defaultSampleFlags: number;
}

/**
 * A decoded sample from a data segment.
 */
export interface Sample {
	/** Raw sample data */
	data: Uint8Array;
	/** Timestamp in microseconds */
	timestamp: number;
	/** Whether this is a video keyframe (sync sample). Always false for audio; see {@link InitSegment.kind}. */
	keyframe: boolean;
	/** Sample duration in microseconds (0 when the fragment doesn't carry one) */
	duration: number;
}

/**
 * Parse an init segment (ftyp + moov) to extract codec description and timescale.
 *
 * @param init - The init segment data
 * @returns Parsed init segment information
 */
export function decodeInitSegment(init: Uint8Array): InitSegment {
	const moov = boxes(required(boxes(init), "moov", "init segment").payload);
	const trak = boxes(required(moov, "trak", "init segment").payload);
	const mdia = boxes(required(trak, "mdia", "init segment").payload);

	// moov > trak > mdia > mdhd for the timescale.
	const mdhd = new Reader(required(mdia, "mdhd", "init segment").payload, "mdhd");
	const { version: mdhdVersion } = mdhd.full();
	mdhd.skip(mdhdVersion === 1 ? 16 : 8);
	const timescale = mdhd.u32();
	if (timescale === 0) throw new Error("mdhd timescale is zero");

	// moov > trak > tkhd for the track ID.
	const tkhdBox = child(trak, "tkhd");
	let trackId = 1;
	if (tkhdBox) {
		const tkhd = new Reader(tkhdBox.payload, "tkhd");
		const { version } = tkhd.full();
		tkhd.skip(version === 1 ? 16 : 8);
		trackId = tkhd.u32();
	}

	// moov > trak > mdia > hdlr for the track kind.
	const hdlr = new Reader(required(mdia, "hdlr", "init segment").payload, "hdlr");
	hdlr.full();
	hdlr.skip(4);
	const handlerType = String.fromCharCode(hdlr.u8(), hdlr.u8(), hdlr.u8(), hdlr.u8());
	const kind = handlerType === "soun" ? "audio" : handlerType === "vide" ? "video" : undefined;
	if (!kind) {
		throw new Error(`Unsupported track handler: ${handlerType}`);
	}

	const entries = sampleEntries(mdia);
	if (entries.length === 0) throw new Error("No sample entry found in init segment");

	// Extract the codec-specific description from the first sample entry.
	const description = extractDescription(entries[0]);

	// moov > mvex > trex for this track's default sample values: the bottom of the fallback chain
	// when tfhd and trun don't specify them.
	const mvex = child(moov, "mvex");
	let trex: { duration: number; size: number; flags: number } | undefined;
	for (const box of mvex ? boxes(mvex.payload) : []) {
		if (box.type !== "trex") continue;
		const reader = new Reader(box.payload, "trex");
		reader.full();
		if (reader.u32() !== trackId) continue;
		reader.skip(4);
		trex = { duration: reader.u32(), size: reader.u32(), flags: reader.u32() };
		break;
	}

	return {
		description,
		timescale,
		trackId,
		kind,
		defaultSampleDuration: trex?.duration ?? 0,
		defaultSampleSize: trex?.size ?? 0,
		defaultSampleFlags: trex?.flags ?? 0,
	};
}

/** The sample entries of a track's moov > trak > mdia > minf > stbl > stsd. */
function sampleEntries(mdia: Box[]): Box[] {
	const minf = boxes(required(mdia, "minf", "init segment").payload);
	const stbl = boxes(required(minf, "stbl", "init segment").payload);
	const { payload } = required(stbl, "stsd", "init segment");
	const stsd = new Reader(payload, "stsd");
	stsd.full();
	if (stsd.u32() === 0) return [];
	const entries = boxes(payload.subarray(8));
	// A counted list, unlike the containers around it, leaves no room for padding.
	const last = entries.at(-1)?.payload ?? payload.subarray(0, 8);
	if (last.byteOffset + last.byteLength !== payload.byteOffset + payload.byteLength) {
		throw new Error("Trailing bytes in stsd box");
	}
	return entries;
}

/** The box holding a sample entry's codec configuration, undefined without one or for an unlisted entry. */
function configBox(entry: Box): Box | undefined {
	const layout = SAMPLE_ENTRIES.get(entry.type);
	if (!layout) return undefined;
	if (entry.payload.byteLength < layout.fields) throw new Error(`Truncated ${entry.type} sample entry`);
	return child(boxes(entry.payload.subarray(layout.fields)), layout.config);
}

/**
 * Extract codec-specific description from a sample entry.
 * The description is codec-specific: avcC for H.264, hvcC for H.265, esds for AAC.
 */
function extractDescription(entry: Box): Uint8Array | undefined {
	const box = configBox(entry);
	if (box?.type === "avcC" || box?.type === "hvcC") return new Uint8Array(box.payload);
	// esds payload has nested descriptors; extract the AudioSpecificConfig (tag 0x05).
	if (box?.type === "esds") return extractAudioSpecificConfig(box.payload);
	return undefined;
}

/** One sample entry of an init segment: a codec one of its tracks may use. */
export interface SampleEntry {
	/** The entry's four-character type, such as `avc1` or `Opus`. */
	type: string;
	/**
	 * The codec configuration: the payload of an `avcC`, `hvcC`, `av1C`, `vpcC`, or `dOps` box, or the
	 * AudioSpecificConfig of an `esds` that has one. Undefined for any other entry.
	 */
	config?: Uint8Array;
}

/**
 * Read every sample entry of every track in an init segment, in order, without choosing a track.
 *
 * Throws on a malformed box, or on a known codec's entry whose configuration is missing, truncated,
 * or of an unknown version.
 *
 * @param init - The init segment data
 * @returns The sample entries, their configurations viewing `init`
 */
export function decodeSampleEntries(init: Uint8Array): SampleEntry[] {
	const moov = boxes(required(boxes(init), "moov", "init segment").payload);
	return moov
		.filter((box) => box.type === "trak")
		.flatMap((trak) => sampleEntries(boxes(required(boxes(trak.payload), "mdia", "init segment").payload)))
		.map((entry) => {
			const layout = SAMPLE_ENTRIES.get(entry.type);
			if (!layout) return { type: entry.type };
			const box = configBox(entry);
			if (!box) throw new Error(`No ${layout.config} box found in ${entry.type} sample entry`);
			if (box.type === "esds") return { type: entry.type, config: extractAudioSpecificConfig(box.payload) };
			checkConfig(box);
			return { type: entry.type, config: box.payload };
		});
}

/** Refuse a codec configuration box of an unknown version, or one too short for its fields. */
function checkConfig({ type, payload }: Box): void {
	const reader = new Reader(payload, type);
	const version = (expected: number) => {
		const found = reader.u8();
		if (found !== expected) throw new Error(`Unsupported ${type} version ${found}`);
	};
	// NAL units, each behind a 16-bit length.
	const nals = (count: number) => {
		for (let i = 0; i < count; i++) reader.skip(reader.u16());
	};
	if (type === "avcC") {
		version(1);
		reader.skip(4); // profile, compatibility, level, and lengthSizeMinusOne
		nals(reader.u8() & 0x1f);
		nals(reader.u8());
	} else if (type === "hvcC") {
		reader.skip(22); // through lengthSizeMinusOne
		for (let arrays = reader.u8(); arrays > 0; arrays--) {
			reader.skip(1); // NAL_unit_type
			nals(reader.u16());
		}
	} else if (type === "av1C") {
		version(0x81); // the marker bit, then version 1
		reader.skip(3);
	} else if (type === "vpcC") {
		version(1);
		reader.skip(11); // flags through codecInitializationDataSize
	} else if (type === "dOps") {
		version(0);
		const channels = reader.u8();
		reader.skip(8); // PreSkip, InputSampleRate, and OutputGain
		// Any ChannelMappingFamily but 0 carries StreamCount, CoupledCount, and a mapping per channel.
		if (reader.u8() !== 0) reader.skip(2 + channels);
	}
}

/**
 * Extract AudioSpecificConfig from an esds box payload.
 * The esds contains nested descriptors: ES_Descriptor (0x03) → DecoderConfigDescriptor (0x04)
 * → DecoderSpecificInfo (0x05). The DecoderSpecificInfo payload is the AudioSpecificConfig
 * that AudioDecoder.configure() expects. Undefined when there is none, as for MP3.
 */
function extractAudioSpecificConfig(esds: Uint8Array): Uint8Array | undefined {
	// Skip version + flags (4 bytes).
	const es = descriptor(esds.subarray(4), 0x03);
	if (!es) return undefined;

	// ISO/IEC 14496-1 §7.2.6.5: ES_ID (2), then flags that each add an optional field.
	const flags = es[2];
	if (flags === undefined) throw new Error("Truncated ES_Descriptor");
	let offset = 3;
	if (flags & 0x80) offset += 2; // streamDependenceFlag: dependsOn_ES_ID
	if (flags & 0x40) {
		// URL_Flag: URLlength, then URLstring.
		const length = es[offset];
		if (length === undefined) throw new Error("Truncated ES_Descriptor");
		offset += 1 + length;
	}
	if (flags & 0x20) offset += 2; // OCRstreamFlag: OCR_ES_Id
	if (offset > es.length) throw new Error("Truncated ES_Descriptor");

	const config = descriptor(es.subarray(offset), 0x04);
	if (!config) return undefined;
	// objectTypeIndication (1) + streamType (1) + bufferSizeDB (3) + maxBitrate (4) + avgBitrate (4)
	if (config.length < 13) throw new Error("Truncated DecoderConfigDescriptor");
	return descriptor(config.subarray(13), 0x05);
}

/** The payload of the first descriptor tagged `tag` among the descriptors packed in `data`. */
function descriptor(data: Uint8Array, tag: number): Uint8Array | undefined {
	let offset = 0;
	while (offset < data.length) {
		const found = data[offset++];

		// Variable-length size: up to 4 bytes, high bit = continuation.
		let size = 0;
		for (let i = 0; ; i++) {
			const b = data[offset++];
			if (b === undefined || i === 4) throw new Error("Truncated descriptor size");
			size = (size << 7) | (b & 0x7f);
			if ((b & 0x80) === 0) break;
		}
		if (offset + size > data.length) throw new Error("Truncated descriptor");

		if (found === tag) return data.subarray(offset, offset + size);
		offset += size;
	}
	return undefined;
}

/** `sample_is_non_sync_sample`, bit 16 of the ISO/IEC 14496-12 sample flags. */
const NON_SYNC = 0x0001_0000;

/** `sample_depends_on == 1`: the sample references others. */
const DEPENDS_ON_OTHERS = 0x0100_0000;

/**
 * Whether sample flags describe a sync sample: `sample_is_non_sync_sample` clear and not declared to
 * reference other samples, the rule ffmpeg applies and `moq-mux` mirrors. Flags that say nothing
 * (zero) describe a sync sample.
 */
function isSync(flags: number): boolean {
	return (flags & (NON_SYNC | DEPENDS_ON_OTHERS)) === 0;
}

/**
 * Parse a data segment (moof + mdat) to extract raw samples.
 *
 * Sample duration/size/flags fall back through trun → tfhd → trex (init segment)
 * per ISO/IEC 14496-12 §8.8.7. The init segment's trex defaults are required for
 * fragments where the encoder only set them once in moov (e.g. gstreamer passthrough).
 *
 * The moq-net `timestamp` is the broadcast timeline: the fragment's earliest sample presents at
 * it. `tfdt` and the composition offsets only place the samples relative to each other, since a
 * publisher may move a passthrough track to another timeline without rewriting the payload.
 * An untimed frame (`undefined`) has no broadcast time, so its samples present at the time
 * `tfdt` gives them.
 *
 * @param segment - The moof + mdat data
 * @param init - Parsed init segment (provides timescale and trex defaults)
 * @param timestamp - The moq-net frame timestamp carrying this segment; an unscaled one, a
 *   scale-less track's group key, carries no time, so the samples keep their `tfdt` times
 * @returns Array of decoded samples
 */
export function decodeDataSegment(segment: Uint8Array, init: InitSegment, timestamp: Time.Timestamp): Sample[] {
	// moof and mdat at the top level; the moof's first byte is where CMAF data offsets count from.
	const top = boxes(segment);
	const moof = required(top, "moof", "data segment");
	const mdat = required(top, "mdat", "data segment");

	const traf = boxes(required(boxes(moof.payload), "traf", "data segment").payload);

	// moof > traf > tfdt for the base media decode time.
	let baseDecodeTime = 0;
	const tfdtBox = child(traf, "tfdt");
	if (tfdtBox) {
		const tfdt = new Reader(tfdtBox.payload, "tfdt");
		baseDecodeTime = tfdt.full().version === 1 ? tfdt.u64() : tfdt.u32();
	}

	// moof > traf > tfhd for default sample values, falling back to trex from the init segment.
	let defaultDuration = init.defaultSampleDuration;
	let defaultSize = init.defaultSampleSize;
	let defaultFlags = init.defaultSampleFlags;
	const tfhdBox = child(traf, "tfhd");
	if (tfhdBox) {
		const tfhd = new Reader(tfhdBox.payload, "tfhd");
		const { flags } = tfhd.full();
		tfhd.skip(4); // track_ID
		// Samples are read from the mdat front to back, so each run must start where the previous
		// one ended. A run's dataOffset counts from the moof's first byte (CMAF's
		// default-base-is-moof).
		if (flags & 0x01)
			throw new Error("tfhd base_data_offset is unsupported: CMAF data offsets count from the moof");
		if (flags & 0x02) tfhd.skip(4); // sample_description_index
		if (flags & 0x08) defaultDuration = tfhd.u32();
		if (flags & 0x10) defaultSize = tfhd.u32();
		if (flags & 0x20) defaultFlags = tfhd.u32();
	}

	// moof > traf > trun for sample info. A traf may split its samples across several runs,
	// which continue one decode timeline and one mdat.
	const truns = traf.filter((box) => box.type === "trun");
	if (truns.length === 0) {
		throw new Error("No trun box found in data segment");
	}

	if (mdat.offset < moof.offset) {
		throw new Error("mdat must follow the moof");
	}
	const mdatData = mdat.payload;
	const dataStart = mdatData.byteOffset - segment.byteOffset - moof.offset;

	const samples: Sample[] = [];
	const ptss: number[] = [];

	let dataOffset = 0;
	let decodeTime = baseDecodeTime;

	for (const box of truns) {
		const trun = new Reader(box.payload, "trun");
		const { version, flags } = trun.full();
		const sampleCount = trun.u32();
		if (flags & 0x01) {
			const runOffset = trun.i32();
			if (runOffset !== dataStart + dataOffset) {
				throw new Error(
					`trun data_offset ${runOffset} doesn't start at the next sample (${dataStart + dataOffset})`,
				);
			}
		}
		const firstSampleFlags = flags & 0x04 ? trun.u32() : undefined;

		// Each sample's table entry is read as it is reached, never materialized up front, so the
		// count is checked against what backs it before any sample: a table must hold every entry
		// it declares, and a run sized by the defaults must fit in the mdat left.
		const entry =
			4 * ((flags & 0x100 ? 1 : 0) + (flags & 0x200 ? 1 : 0) + (flags & 0x400 ? 1 : 0) + (flags & 0x800 ? 1 : 0));
		if (entry * sampleCount > trun.remaining) {
			throw new Error(
				`trun declares ${sampleCount} samples but its table holds ${Math.floor(trun.remaining / entry)}`,
			);
		}
		if (!(flags & 0x200) && defaultSize > 0 && sampleCount * defaultSize > mdatData.length - dataOffset) {
			throw new Error(
				`trun declares ${sampleCount} samples of ${defaultSize} bytes, past the ${mdatData.length - dataOffset} mdat bytes left`,
			);
		}

		for (let i = 0; i < sampleCount; i++) {
			const sampleDuration = flags & 0x100 ? trun.u32() : defaultDuration;
			const sampleSize = flags & 0x200 ? trun.u32() : defaultSize;
			const entryFlags = flags & 0x400 ? trun.u32() : undefined;
			const compositionOffset = flags & 0x800 ? (version === 1 ? trun.i32() : trun.u32()) : 0;

			// Validate sample size - must be positive to produce valid data
			if (sampleSize <= 0) {
				throw new Error(`Invalid sample size ${sampleSize} for sample ${i} in trun`);
			}

			// Bounds check before slicing to prevent reading past mdat data
			if (dataOffset + sampleSize > mdatData.length) {
				throw new Error(
					`Sample ${i} would overflow mdat: offset=${dataOffset}, size=${sampleSize}, mdatLength=${mdatData.length}`,
				);
			}

			const sampleFlags =
				i === 0 && firstSampleFlags !== undefined ? firstSampleFlags : (entryFlags ?? defaultFlags);

			// One copy, so a held sample doesn't pin the whole segment.
			const data = mdatData.slice(dataOffset, dataOffset + sampleSize);
			dataOffset += sampleSize;

			ptss.push(decodeTime + compositionOffset);
			const duration = Math.round((sampleDuration * 1_000_000) / init.timescale);

			// Audio never reports a keyframe: every audio sample is a sync sample, and the group
			// start is the consumer's to mark.
			const keyframe = init.kind === "video" && isSync(sampleFlags);

			// Set below, once the earliest presentation time is known.
			samples.push({ data, timestamp: 0, keyframe, duration });

			decodeTime += sampleDuration;
		}
	}

	// A loop, not `Math.min(...ptss)`: a long fragment's sample count can exceed the argument limit.
	// A peer may publish a scale-less track, so an unscaled timestamp keeps `tfdt` rather than throw.
	const timed = timestamp.scale !== undefined;
	let earliest = 0;
	if (timed) {
		earliest = Number.POSITIVE_INFINITY;
		for (const pts of ptss) earliest = Math.min(earliest, pts);
	}
	const anchor = timed ? timestamp.asMicros() : 0;
	for (const [i, sample] of samples.entries()) {
		sample.timestamp = Math.round(anchor + ((ptss[i] - earliest) * 1_000_000) / init.timescale);
	}

	return samples;
}
