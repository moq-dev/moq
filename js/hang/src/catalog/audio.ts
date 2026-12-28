import * as z from "zod/mini";
import { compareName, compareNumber } from "./compare.ts";
import { ContainerSchema } from "./container.ts";
import { hexSchema } from "./hex.ts";
import { u53Schema } from "./integers.ts";
import { RelativeBroadcastSchema } from "./path.ts";
import { codecNumber, countSchema, renditions } from "./section.ts";

/**
 * Whether `codec` parses: an AAC string names its object type, while any other string is carried
 * as a codec this build may not decode. Mirrors the Rust `AudioCodec` parser.
 */
function codecValid(codec: string): boolean {
	if (codec.startsWith("mp4a.40.")) return codecNumber(codec.slice("mp4a.40.".length), 10, 0xff);
	return true;
}

const AudioConfigFields = z.object({
	/**
	 * Optional reference to another broadcast that publishes this track, expressed
	 * relative to the broadcast that served this catalog (e.g. "./source").
	 * If unset, the track lives in the same broadcast as the catalog.
	 */
	broadcast: z.optional(RelativeBroadcastSchema),
	/**
	 * The track's name in its broadcast, when it differs from this entry's ID (its key in the
	 * catalog). Absent means the ID is the track name. Resolve it with `track`.
	 */
	track: z.optional(z.string()),

	/** Human-readable rendition name for track pickers. */
	label: z.optional(z.string()),

	/** The BCP-47 language tag (e.g. "en", "es-419"), if known. */
	lang: z.optional(z.string()),

	/**
	 * Registered WebCodecs codec string, or Hang's "pcm" extension for
	 * interleaved little-endian IEEE-754 binary32 samples.
	 */
	codec: z.string().check(z.refine(codecValid, "malformed codec string")),

	/** The container format, used to decode the timestamp and more. */
	container: ContainerSchema,

	/**
	 * The codec's decoder configuration record, hex-encoded, for codecs that have one. When present, a
	 * decoder can be configured from the catalog alone; otherwise the configuration is in-band.
	 */
	description: z.optional(hexSchema),

	/** The sample rate of the audio in Hz, never zero. */
	sampleRate: countSchema,

	/** The number of channels in the audio, never zero. */
	numberOfChannels: countSchema,

	/**
	 * What the decoded channels carry. Absent means the codec's own channel order. "ambisonic" is
	 * full-sphere AmbiX (ACN order, SN3D normalization) whose order follows from numberOfChannels,
	 * a square of at least 4. Typed as a plain string so an unrecognized layout survives a
	 * republish; a consumer treats one as absent.
	 */
	layout: z.optional(z.string()),

	// TODO: Support up to Number.MAX_SAFE_INTEGER
	/** The maximum bitrate of the audio in bits per second. */
	bitrate: z.optional(u53Schema),

	/**
	 * Whether this rendition may be selected. When false, no frames are coming and a consumer
	 * must not select it. Default: true, so publishers only write it when false.
	 */
	enabled: z.optional(z.boolean()),

	/** Whether this rendition may be selected automatically. Default: true, so publishers only
	 * write it when false. Explicit viewer choices may still select it. */
	autoselect: z.optional(z.boolean()),

	/** Higher values are preferred after explicit viewer track or language choices. Default: 0. */
	preference: z.optional(z.int32()),

	/**
	 * The largest media span the publisher hands to the transport behind a frame's presentation
	 * timestamp, in whole milliseconds rounded up: the reorder delay of a frame presented after
	 * frames decoded behind it, or the span of a batch written together. The player's jitter buffer
	 * should be at least this large. Absent when the publisher measured none.
	 *
	 * Measured from media timestamps alone, so a frame written in presentation order adds nothing,
	 * whatever the frame rate; encoder latency and the network don't count. It only ever grows over
	 * the life of a stream.
	 */
	jitter: z.optional(
		z.pipe(
			u53Schema,
			z.transform((value) => (value === 0 ? undefined : value)),
		),
	),

	/**
	 * After a non-continuous join, decode from the group start, present at start plus warmup,
	 * and join that many milliseconds earlier.
	 */
	warmup: z.optional(u53Schema),

	/**
	 * How far this rendition's frames persistently trail what the broadcast's other renditions
	 * already wrote: the least any frame trails within a window of a second or more, and the
	 * largest of those windows, in whole milliseconds rounded up. A player holds `delay + jitter`
	 * for it and never subtracts one rendition's `delay` from another's. Absent on a rendition that
	 * trails nothing. It only ever grows over the life of a stream.
	 */
	delay: z.optional(
		z.pipe(
			u53Schema,
			z.transform((value) => (value === 0 ? undefined : value)),
		),
	),
});

/**
 * Schema for a single audio rendition's decoder config.
 * Mirrors WebCodecs AudioDecoderConfig (https://w3c.github.io/webcodecs/#audio-decoder-config).
 */
export const AudioConfigSchema = AudioConfigFields.check(
	z.refine((c) => c.codec !== "pcm" || c.description === undefined, "PCM must omit description"),
	z.refine(
		(c) => c.codec !== "pcm" || c.bitrate === undefined || c.bitrate === c.sampleRate * c.numberOfChannels * 32,
		"PCM bitrate must equal sampleRate * numberOfChannels * 32",
	),
	z.refine((c) => c.layout !== "ambisonic" || isAmbisonic(c.numberOfChannels), {
		message: "ambisonic audio needs a square channel count of at least 4",
	}),
);

// (order + 1)² channels for an order of at least 1.
function isAmbisonic(channels: number): boolean {
	const order = Math.round(Math.sqrt(channels));
	return order >= 2 && order * order === channels;
}

/** Schema for the catalog audio section: a map of rendition ID to rendition config. */
export const AudioSchema = z.object({
	/**
	 * A map of rendition ID (its track name unless the rendition sets `track`) to rendition configuration; a malformed rendition refuses the catalog.
	 * This is not an array so it will work with JSON Merge Patch.
	 */
	renditions: renditions(AudioConfigSchema),
});

/** Decoder config for a single audio rendition. */
export type AudioConfig = z.infer<typeof AudioConfigSchema>;

/** Rank audio best first: enabled, preference, bitrate, sample rate, channels, and name. */
export function ranked(renditions: Record<string, AudioConfig>): [string, AudioConfig][] {
	return Object.entries(renditions).sort(
		(left, right) =>
			compareNumber(Number(left[1].enabled !== false), Number(right[1].enabled !== false)) ||
			compareNumber(left[1].preference ?? 0, right[1].preference ?? 0) ||
			compareNumber(left[1].bitrate, right[1].bitrate) ||
			compareNumber(left[1].sampleRate, right[1].sampleRate) ||
			compareNumber(left[1].numberOfChannels, right[1].numberOfChannels) ||
			compareName(left[0], right[0]),
	);
}
