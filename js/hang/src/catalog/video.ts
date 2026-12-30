import * as z from "zod/mini";
import type { Shape } from "../shape.ts";
import { compareName, compareNumber } from "./compare.ts";
import { type Container, ContainerSchema } from "./container.ts";
import { type Hex, hexSchema } from "./hex.ts";
import { type U8, type U53, u8Schema, u53Schema } from "./integers.ts";
import { type RelativeBroadcast, RelativeBroadcastSchema } from "./path.ts";
import { codecNumber, countSchema, renditions } from "./section.ts";
import { ENTRY_VERSION } from "./version.ts";
import { contains, type WindowTimestamp } from "./window.ts";

// av01.<profile>.<level><tier>.<bitDepth>, optionally followed by every one of .<monochrome>
// .<chromaSubsampling><chromaSamplePosition>.<colorPrimaries>.<transfer>.<matrix>.<fullRange>.
const AV1 = /^av01\.[0-2]\.[0-9]{2}[MH]\.[0-9]{2}(\.[01]\.[01]{2}[0-3]\.[0-9]{2}\.[0-9]{2}\.[0-9]{2}\.[01])?$/;

// vp09.<profile>.<level>.<bitDepth>, optionally followed by all five color fields, each two digits.
const VP9 = /^vp09(\.[0-9]{2}){3}((\.[0-9]{2}){4}\.0[01])?$/;

// hvc1/hev1.<space?><profile>.<compatibility>.<tier><level>[.<constraint>]{0,6}
function hevcValid(codec: string): boolean {
	const [, profile, compatibility, level, ...constraints] = codec.split(".");
	if (profile === undefined || level === undefined) return false;
	// general_profile_space is two bits, and 0 has no letter.
	const idc = /^[A-C]/.test(profile) ? profile.slice(1) : profile;
	if (!codecNumber(idc, 10, 0xff) || !codecNumber(compatibility, 16, 0xffff_ffff)) return false;
	if (!/^[HL]/.test(level) || !codecNumber(level.slice(1), 10, 0xff)) return false;
	// Tolerate one empty trailing field (a dangling '.') emitted by older encoders and muxers.
	if (constraints.at(-1) === "") constraints.pop();
	return constraints.length <= 6 && constraints.every((constraint) => codecNumber(constraint, 16, 0xff));
}

/**
 * Whether `codec` parses: a known codec's string must carry its parameters, while any other string
 * is carried as a codec this build may not decode. Mirrors the Rust `VideoCodec` parser.
 */
function codecValid(codec: string): boolean {
	if (codec.startsWith("avc1.") || codec.startsWith("avc3.")) return /^avc[13]\.[0-9a-fA-F]{6}$/.test(codec);
	if (codec.startsWith("hvc1.") || codec.startsWith("hev1.")) return hevcValid(codec);
	if (codec.startsWith("vp09.")) return VP9.test(codec);
	if (codec.startsWith("av01.")) return AV1.test(codec);
	return true;
}

/**
 * A CIE 1931 xy chromaticity coordinate.
 *
 * @internal
 */
export const ChromaticitySchema = z.object({
	/** The x chromaticity coordinate. */
	x: z.number(),
	/** The y chromaticity coordinate. */
	y: z.number(),
});

// A CTA-861.3 light level in candelas per square metre; zero means unknown.
const lightSchema = z.number().check(z.int(), z.nonnegative(), z.lte(0xffff));

/**
 * The display a rendition was mastered on, as SMPTE ST 2086, luminance in cd/m².
 *
 * @internal
 */
export const MasteringSchema = z.object({
	/** The red primary. */
	red: ChromaticitySchema,
	/** The green primary. */
	green: ChromaticitySchema,
	/** The blue primary. */
	blue: ChromaticitySchema,
	/** The white point. */
	white: ChromaticitySchema,
	/** The display's maximum luminance, in cd/m². */
	maxLuminance: z.number(),
	/** The display's minimum luminance, in cd/m². */
	minLuminance: z.number(),
});

/**
 * A rendition's light levels, as CTA-861.3.
 *
 * @internal
 */
export const ContentLightSchema = z.object({
	/** The maximum content light level, in cd/m²; zero means unknown. */
	maxCll: lightSchema,
	/** The maximum frame-average light level, in cd/m²; zero means unknown. */
	maxFall: lightSchema,
});

/**
 * Schema for the colour a rendition's pixels carry. The code points are ITU-T H.273's, which every
 * codec and container shares; an absent field was left unspecified by the source.
 */
export const ColorSchema: z.ZodMiniType<Color> = z.object({
	primaries: z.optional(u8Schema),
	transfer: z.optional(u8Schema),
	matrix: z.optional(u8Schema),
	range: z.optional(z.enum(["limited", "full"])),
	mastering: z.optional(MasteringSchema),
	contentLight: z.optional(ContentLightSchema),
} satisfies Shape<Color>);

/** The colour a rendition's pixels carry: H.273 code points plus static HDR metadata. */
export type Color = {
	/** H.273 ColourPrimaries: 1 is BT.709, 9 is BT.2020. */
	primaries?: U8 | undefined;
	/** H.273 TransferCharacteristics: 1 is BT.709, 16 is PQ, 18 is HLG. */
	transfer?: U8 | undefined;
	/** H.273 MatrixCoefficients: 0 is RGB, 1 is BT.709, 9 is BT.2020 non-constant luminance. */
	matrix?: U8 | undefined;
	/** The numeric range of the samples: studio swing, or every code used. */
	range?: "limited" | "full" | undefined;
	/** The display the content was mastered on, as SMPTE ST 2086, luminance in cd/m². */
	mastering?:
		| {
				/** The red primary. */
				red: {
					/** The x chromaticity coordinate. */
					x: number;
					/** The y chromaticity coordinate. */
					y: number;
				};
				/** The green primary. */
				green: {
					/** The x chromaticity coordinate. */
					x: number;
					/** The y chromaticity coordinate. */
					y: number;
				};
				/** The blue primary. */
				blue: {
					/** The x chromaticity coordinate. */
					x: number;
					/** The y chromaticity coordinate. */
					y: number;
				};
				/** The white point. */
				white: {
					/** The x chromaticity coordinate. */
					x: number;
					/** The y chromaticity coordinate. */
					y: number;
				};
				/** The display's maximum luminance, in cd/m². */
				maxLuminance: number;
				/** The display's minimum luminance, in cd/m². */
				minLuminance: number;
		  }
		| undefined;
	/** The content's light levels, as CTA-861.3. */
	contentLight?:
		| {
				/** The maximum content light level, in cd/m²; zero means unknown. */
				maxCll: number;
				/** The maximum frame-average light level, in cd/m²; zero means unknown. */
				maxFall: number;
		  }
		| undefined;
};

/** The projection kinds this build knows. */
const KNOWN_PROJECTIONS = ["rectilinear", "equirectangular"];

/**
 * Schema for how a rendition's picture maps onto the viewer's field of view. Absent means rectilinear.
 *
 * An unrecognized kind parses as `{ kind: "unknown", raw }` instead of throwing, and a consumer treats
 * it as absent. A recognized kind only parses through its own schema, so a malformed one throws.
 */
export const ProjectionSchema: z.ZodMiniType<Projection> = z.union([
	z.discriminatedUnion("kind", [
		z.object({
			kind: z.literal("rectilinear"),
		}),
		z.object({
			kind: z.literal("equirectangular"),
			fov: z.optional(z.number().check(z.positive(), z.lte(360))),
		}),
	]),
	z.pipe(
		z.looseObject({
			kind: z.string().check(
				z.refine((kind) => !KNOWN_PROJECTIONS.includes(kind), {
					message: "recognized projection kind must match its own schema",
				}),
			),
		}),
		z.transform((raw) => ({
			kind: "unknown" as const,
			raw,
		})),
	),
]);

/** How a rendition's picture maps onto the viewer's field of view. */
export type Projection =
	| {
			/** A flat picture. */
			kind: "rectilinear";
	  }
	| {
			/**
			 * Longitude linear across the width and latitude down the height, the full 180 degrees,
			 * surrounding a viewer at its centre.
			 */
			kind: "equirectangular";
			/** The degrees of longitude the picture spans, centred straight ahead. Absent means 360; VR180 is 180. */
			fov?: number | undefined;
	  }
	| {
			/** A projection kind this build doesn't know; a consumer treats it as absent. */
			kind: "unknown";
			/** The projection as received, kept so a republish preserves it. */
			raw: {
				[key: string]: unknown;
				/** A projection kind this build doesn't know. */
				kind: string;
			};
	  };

/**
 * A rendition's frame rate, which `encode` checks before dropping a zero.
 *
 * @internal
 */
export const FramerateSchema = z.optional(z.number().check(z.gte(0)));

/** Schema for a single video rendition's decoder config. Mirrors WebCodecs VideoDecoderConfig. */
export const VideoConfigSchema: z.ZodMiniType<VideoConfig> = z
	.object({
		broadcast: z.optional(RelativeBroadcastSchema),
		track: z.optional(z.string()),
		start: z.optional(u53Schema),
		end: z.optional(u53Schema),
		timescale: z.optional(countSchema),

		label: z.optional(z.string()),

		codec: z.string().check(z.refine(codecValid, "malformed codec string")),

		container: ContainerSchema,

		description: z.optional(hexSchema),

		codedWidth: z.optional(countSchema),
		codedHeight: z.optional(countSchema),

		displayAspectWidth: z.optional(countSchema),
		displayAspectHeight: z.optional(countSchema),

		color: z.optional(ColorSchema),

		projection: z.optional(ProjectionSchema),

		stereo: z.optional(z.string()),

		interlaced: z.optional(z.boolean()),

		framerate: FramerateSchema,

		reorder: z.optional(u8Schema),

		// TODO: Support up to Number.MAX_SAFE_INTEGER
		bitrate: z.optional(u53Schema),

		enabled: z.optional(z.boolean()),

		preference: z.optional(z.int32()),

		optimizeForLatency: z.optional(z.boolean()),

		jitter: z.optional(
			z.pipe(
				u53Schema,
				z.transform((value) => (value === 0 ? undefined : value)),
			),
		),

		delay: z.optional(
			z.pipe(
				u53Schema,
				z.transform((value) => (value === 0 ? undefined : value)),
			),
		),
	} satisfies Shape<VideoConfig>)
	.check(
		z.refine(
			(c) => c.end === undefined || c.start === undefined || c.end >= c.start,
			"rendition end precedes start",
		),
	);

/**
 * The size in pixels to render the video at.
 *
 * @internal
 */
export const DisplaySchema = z.object({
	/** The width in pixels. */
	width: u53Schema.check(z.lte(0xffff_ffff)),
	/** The height in pixels. */
	height: u53Schema.check(z.lte(0xffff_ffff)),
});

/**
 * Schema for the catalog video section: renditions plus display size, rotation, and flip.
 * Renditions mirror WebCodecs VideoDecoderConfig (https://w3c.github.io/webcodecs/#video-decoder-config).
 */
export const VideoSchema: z.ZodMiniType<Video> = z.object({
	renditions: renditions(VideoConfigSchema, "rendition", ENTRY_VERSION),

	display: z.optional(DisplaySchema),

	rotation: z.optional(z.number()),

	flip: z.optional(z.boolean()),
} satisfies Shape<Video>);

/** The catalog video section. */
export type Video = {
	/**
	 * A map of rendition ID (its track name unless the rendition sets `track`) to rendition configuration; a malformed rendition refuses the catalog.
	 * This is not an array in order for it to work with JSON Merge Patch.
	 */
	renditions: Record<string, VideoConfig>;
	/**
	 * Render the video at this size in pixels.
	 * This is separate from the display aspect ratio because it does not require reinitialization.
	 */
	display?:
		| {
				/** The width in pixels. */
				width: U53;
				/** The height in pixels. */
				height: U53;
		  }
		| undefined;
	/**
	 * The rotation of the video in degrees.
	 * Default: 0
	 */
	rotation?: number | undefined;
	/**
	 * If true, the decoder will flip the video horizontally
	 * Default: false
	 */
	flip?: boolean | undefined;
};

/** Decoder config for a single video rendition. */
export type VideoConfig = {
	/**
	 * Optional reference to another broadcast that publishes this track, expressed
	 * relative to the broadcast that served this catalog (e.g. "./source").
	 * If unset, the track lives in the same broadcast as the catalog.
	 */
	broadcast?: RelativeBroadcast | undefined;
	/**
	 * The track's name in its broadcast, when it differs from this entry's ID (its key in the
	 * catalog). Absent means the ID is the track name. Resolve it with `track`.
	 */
	track?: string | undefined;
	/** Inclusive presentation start in `timescale` units. */
	start?: U53 | undefined;
	/** Exclusive presentation end in `timescale` units. */
	end?: U53 | undefined;
	/** Presentation units per second, defaulting to 1000 (milliseconds). */
	timescale?: U53 | undefined;
	/** Human-readable rendition name for track pickers. */
	label?: string | undefined;
	/** The WebCodecs codec string, as the [codec registry](https://w3c.github.io/webcodecs/codec_registry.html) defines it. */
	codec: string;
	/** The container format, used to decode the timestamp and more. */
	container: Container;
	/**
	 * The codec's decoder configuration record, hex-encoded, for codecs that have one. When present, a
	 * decoder can be configured from the catalog alone; otherwise the configuration is repeated before each keyframe.
	 */
	description?: Hex | undefined;
	/**
	 * The largest width the track carries in pixels, fixed for its name. The picture resizes in
	 * band at a keyframe below this ceiling and `codedHeight`'s, unless the description pins it.
	 */
	codedWidth?: U53 | undefined;
	/** The largest height the track carries in pixels, fixed for its name, as `codedWidth` bounds the width. */
	codedHeight?: U53 | undefined;
	/**
	 * The width term of the aspect ratio the whole picture is displayed at, as WebCodecs'
	 * VideoDecoderConfig `displayAspectWidth`. Absent means the decoded picture's own shape.
	 */
	displayAspectWidth?: U53 | undefined;
	/** The height term of the display aspect ratio, as WebCodecs' `displayAspectHeight`. */
	displayAspectHeight?: U53 | undefined;
	/** The colour the decoded pixels carry, so a renderer need not guess or reparse the bitstream. */
	color?: Color | undefined;
	/** How the picture maps onto the viewer's field of view. Absent means rectilinear. */
	projection?: Projection | undefined;
	/**
	 * How each eye's view is packed into the frame: "mono", "left-right" (left eye in the left
	 * half), or "top-bottom" (left eye in the top half). Absent means mono. Typed as a plain string
	 * so an unrecognized packing survives a republish; a consumer treats one as absent.
	 */
	stereo?: string | undefined;
	/** Each picture weaves two fields, so a renderer deinterlaces it. Absent means progressive. */
	interlaced?: boolean | undefined;
	/** The maximum frame rate of the video in frames per second. */
	framerate?: number | undefined;
	/**
	 * The most frames that can precede a frame in decode order and follow it in presentation order,
	 * as H.264 max_num_reorder_frames and HEVC sps_max_num_reorder_pics count them. 0 declares that
	 * presentation order is decode order. Absent declares nothing: a consumer that authors decode
	 * times infers them from the timestamps instead. Once declared, it holds for the track's life.
	 */
	reorder?: U8 | undefined;
	/** The maximum bitrate of the video in bits per second. */
	bitrate?: U53 | undefined;
	/**
	 * Whether this rendition may be selected. When false, no frames are coming and a consumer
	 * must not select it. Default: true, so publishers only write it when false.
	 */
	enabled?: boolean | undefined;
	/**
	 * Higher is preferred: a player selects among the highest preference it can decode, then by
	 * picture and bitrate within it. A compatibility transcode is -1 so only a player that can't
	 * decode the source pulls it. A player with a viewport first keeps the renditions of its
	 * orientation, so preference ranks within one: a publisher ranks its secondary orientation
	 * lower, and a consumer without a viewport takes the main one. Default: 0, so publishers only
	 * write it when nonzero.
	 */
	preference?: number | undefined;
	/**
	 * If true, the decoder will optimize for latency.
	 * Default: true
	 */
	optimizeForLatency?: boolean | undefined;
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
	jitter?: U53 | undefined;
	/**
	 * How far this rendition's frames persistently trail what the broadcast's other renditions
	 * already wrote: the least any frame trails within a window of a second or more, and the
	 * largest of those windows, in whole milliseconds rounded up. A player holds `delay + jitter`
	 * for it and never subtracts one rendition's `delay` from another's. Absent on a rendition that
	 * trails nothing. It only ever grows over the life of a stream.
	 */
	delay?: U53 | undefined;
};

/** The orientation of a `width` by `height` picture, or undefined when square. */
export function orientationOf(width: number, height: number): "landscape" | "portrait" | undefined {
	if (width > height) return "landscape";
	if (width < height) return "portrait";
	return undefined;
}

/**
 * Which way `config` is shown once rotated, or undefined when square or of unknown size: the
 * section's display size when set, else the rendition's display aspect ratio or coded size, turned
 * by the section's rotation.
 */
export function orientation(section: Video, config: VideoConfig): "landscape" | "portrait" | undefined {
	if (section.display) return orientationOf(section.display.width, section.display.height);
	const aspect = config.displayAspectWidth !== undefined && config.displayAspectHeight !== undefined;
	const width = aspect ? config.displayAspectWidth : config.codedWidth;
	const height = aspect ? config.displayAspectHeight : config.codedHeight;
	if (width === undefined || height === undefined) return undefined;
	const shape = orientationOf(width, height);
	// An odd quarter turn swaps the sides, rounded within one full turn so halfway rounds the
	// same whichever way round the turn is written; a non-finite rotation is ignored. A full turn
	// is added only to a negative remainder, as Rust's `rem_euclid` does: added to a positive one,
	// it can round a rotation just under halfway up onto it.
	const remainder = (section.rotation ?? 0) % 360;
	const rotation = remainder < 0 ? remainder + 360 : remainder;
	const quarters = Math.round(rotation / 90);
	const turned = Number.isFinite(quarters) && quarters % 2 === 1;
	if (!turned || !shape) return shape;
	return shape === "landscape" ? "portrait" : "landscape";
}

/** Rank video best first: enabled, then highest preference, largest picture, highest bitrate, and name. */
export function ranked(renditions: Record<string, VideoConfig>): [string, VideoConfig][] {
	return Object.entries(renditions).sort(compareRanked);
}

/** Rank only renditions whose presentation window covers `playhead`. */
export function rankedAt(renditions: Record<string, VideoConfig>, playhead: WindowTimestamp): [string, VideoConfig][] {
	return ranked(renditions).filter(([, config]) => contains(config, playhead));
}

/**
 * The cap, in bits per second, a typical encoder sets for `pixels` per picture at `framerate`: H.264
 * at 30 fps is `7.2 Mb/s x Mpx / (1 + Mpx / 1.38)`, which levels off toward 10 Mb/s (720p30 is 4 Mb/s
 * and 1080p30 is 6 Mb/s). Frame rate scales it by `(30 + (fps - 30) / 2) / 30`, since delta frames
 * make it less than linear, and the codec by its efficiency against H.264 (an unknown codec counts as
 * H.264). `@moq/publish` and moq-video encode at this cap by default.
 */
export function typicalBitrate(pixels: number, framerate: number, codec: string): number {
	const megapixels = pixels / 1e6;
	const frames = (30 + (framerate - 30) / 2) / 30;
	return Math.trunc(((7_200_000 * megapixels) / (1 + megapixels / 1.38)) * frames * bitrateScale(codec));
}

// What a codec needs against H.264 for the same picture, by the family prefix rs/hang parses.
function bitrateScale(codec: string): number {
	if (codec.startsWith("hvc1.") || codec.startsWith("hev1.")) return 0.7;
	if (codec.startsWith("vp09.")) return 0.8;
	if (codec.startsWith("av01.")) return 0.6;
	if (codec === "vp8") return 1.1;
	return 1.0;
}

/**
 * The declared `bitrate`, else the cap a typical encoder sets for the rendition's coded size, frame
 * rate (30 when undeclared), and codec ({@link typicalBitrate}); undefined without a coded size. A
 * consumer ranking renditions by bandwidth uses this for one that declares no bitrate, such as a
 * transcoder's copy of an ingested source, rather than leaving it unranked.
 */
export function expectedBitrate(config: VideoConfig): number | undefined {
	if (config.bitrate !== undefined) return config.bitrate;
	if (!config.codedWidth || !config.codedHeight) return undefined;
	const framerate = config.framerate && config.framerate > 0 ? config.framerate : 30;
	return typicalBitrate(config.codedWidth * config.codedHeight, framerate, config.codec);
}

/** Coded pixel count. A missing side is zero, so an unknown picture ranks below a known one. */
function pictureArea(config: VideoConfig): number {
	return (config.codedWidth ?? 0) * (config.codedHeight ?? 0);
}

function compareRanked(left: [string, VideoConfig], right: [string, VideoConfig]): number {
	return (
		compareNumber(Number(left[1].enabled !== false), Number(right[1].enabled !== false)) ||
		compareNumber(left[1].preference ?? 0, right[1].preference ?? 0) ||
		compareNumber(pictureArea(left[1]), pictureArea(right[1])) ||
		compareNumber(left[1].bitrate, right[1].bitrate) ||
		compareName(left[0], right[0])
	);
}
