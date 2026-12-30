import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { DEFAULT_TIMESCALE } from "@moq/hang/catalog";
import type * as Container from "@moq/hang/container";

const OPUS_RATE = 48_000;
const AAC_LC_FRAME_SAMPLES = 1024;
const AAC_HE_FRAME_SAMPLES = 2048;
const MP3_MPEG1_FRAME_SAMPLES = 1152;
const MP3_MPEG2_FRAME_SAMPLES = 576;
const MP3_MPEG1_MIN_SAMPLE_RATE = 32000;

/** The catalog fields that determine the demuxer and WebCodecs decoder instance. */
export type DecoderConfig = Pick<
	Catalog.AudioConfig,
	"codec" | "container" | "description" | "sampleRate" | "numberOfChannels" | "warmup"
> & {
	start?: Catalog.AudioConfig["start"];
	timescale?: Catalog.AudioConfig["timescale"];
};

/** The routing and decoder state whose changes require a replacement subscription. */
export type PlaybackIdentity = {
	broadcast: Catalog.AudioConfig["broadcast"];
	track: Catalog.AudioConfig["track"];
	decoder: DecoderConfig;
};

/** Reduce a rendition config to the fields that require a new decoder. */
export function decoderConfig(config: Catalog.AudioConfig): DecoderConfig {
	return {
		codec: config.codec,
		container: config.container,
		description: config.description,
		sampleRate: config.sampleRate,
		numberOfChannels: config.numberOfChannels,
		warmup: config.warmup,
		...(config.start === undefined
			? {}
			: {
					start: config.start,
					timescale: config.timescale ?? Catalog.u53(DEFAULT_TIMESCALE),
				}),
	};
}

/** Return a stable cache key for the fields used by the decoder support probe. */
export function decoderConfigKey(config: Catalog.AudioConfig): string {
	return JSON.stringify(decoderConfig(config));
}

/** Reduce a rendition config to the fields that require a replacement subscription. */
export function playbackIdentity(config: Catalog.AudioConfig): PlaybackIdentity {
	return {
		broadcast: config.broadcast,
		track: config.track,
		decoder: decoderConfig(config),
	};
}

const OPUS_HEAD = new TextEncoder().encode("OpusHead");

/**
 * The description to configure WebCodecs with: the catalog's, or the init segment's when it has none.
 *
 * An Opus stream past stereo cannot decode without its OpusHead's channel mapping, but Chromium then
 * trims the header's pre-skip itself, again after every flush. The decoder's Terminal owns that trim,
 * gap resumes included, so WebCodecs gets a copy with the pre-skip zeroed. WebCodecs reads only a
 * signed OpusHead, so a dOps or an unsigned header stays dropped, as before.
 */
export function decoderDescription(codec: string, description: Uint8Array | undefined): Uint8Array | undefined {
	if (!description || codec !== "opus") return description;
	if (!OPUS_HEAD.every((byte, index) => description[index] === byte)) return undefined;
	// Validates the header's length.
	Catalog.Opus.preSkip(description);
	const copy = description.slice();
	// The two little-endian bytes after the version and channel count.
	copy.fill(0, OPUS_HEAD.length + 2, OPUS_HEAD.length + 4);
	return copy;
}

/**
 * A frame's duration as a constant over the catalog's sample rate, for codecs that fix it. AAC
 * with an AudioSpecificConfig is reckoned by its core's frame length and rate instead, which SBR
 * may double.
 *
 * Undefined for Opus, whose packets state their own duration (see `Catalog.Opus.packetSamples`), and
 * for codecs with no constant. Never learned from observed timestamps.
 */
export function frameDuration(config: FrameConfig): Duration | undefined {
	const aac = aacFrameDuration(config);
	if (aac !== undefined) return aac;
	const samples = frameSamples(config);
	if (samples === undefined) return undefined;
	return Duration.millis((samples * 1000) / config.sampleRate);
}

/**
 * A frame's own duration, when it states one: the container's per-sample duration (CMAF), else the
 * duration an Opus packet declares in its TOC byte (RFC 6716 §3.1), always reckoned at 48 kHz.
 * CMAF reports an implicit duration as zero, which states nothing.
 */
export function packetDuration(codec: string, frame: Container.Frame): Duration | undefined {
	if (frame.duration !== undefined && !frame.duration.isZero()) return frame.duration;
	if (!codec.startsWith("opus")) return undefined;
	const samples = Catalog.Opus.packetSamples(frame.payload);
	return samples === undefined ? undefined : Duration.millis((samples * 1000) / OPUS_RATE);
}

// A catalog rendition (hex `description`) or the WebCodecs config built from one (bytes).
type FrameConfig = {
	readonly codec: string;
	readonly sampleRate: number;
	readonly description?: string | AllowSharedBufferSource;
};

function frameSamples(config: FrameConfig): number | undefined {
	switch (Catalog.Aac.objectType(config.codec)) {
		case 2:
			return AAC_LC_FRAME_SAMPLES;
		// HE-AAC (v1 and v2) doubles the output rate of its AAC-LC core.
		case 5:
		case 29:
			return AAC_HE_FRAME_SAMPLES;
		case undefined:
			break;
	}
	if (config.codec === "mp3") {
		// MPEG-1 Layer III has 1152 samples per frame; MPEG-2/2.5 have 576.
		return config.sampleRate >= MP3_MPEG1_MIN_SAMPLE_RATE ? MP3_MPEG1_FRAME_SAMPLES : MP3_MPEG2_FRAME_SAMPLES;
	}
	return undefined;
}

// How long an AAC track's AudioSpecificConfig codes each frame, or undefined without an AAC-LC core.
function aacFrameDuration(config: FrameConfig): Duration | undefined {
	const description = config.description;
	if (!description || Catalog.Aac.objectType(config.codec) === undefined) return undefined;
	const bytes =
		typeof description === "string"
			? Catalog.Hex.toBytes(description)
			: ArrayBuffer.isView(description)
				? new Uint8Array(description.buffer, description.byteOffset, description.byteLength)
				: new Uint8Array(description);
	const asc = Catalog.Aac.parseConfig(bytes);
	if (asc?.frameSamples === undefined) return undefined;
	return Duration.millis((asc.frameSamples * 1000) / asc.coreSampleRate);
}
