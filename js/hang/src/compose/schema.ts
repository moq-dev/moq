import { Duration } from "@moq/clock";
import * as Moq from "@moq/net";
import * as z from "zod/mini";
import { RelativeBroadcastSchema } from "../catalog/path.ts";
import { idMapSchema } from "../snapshot.ts";

/** The composition track's name. */
export const TRACK = "compose.json";

/** The final path segment suffix opting a broadcast into composition. */
export const SUFFIX = ".compose";

/** The `compose.json` version this package reads and writes. */
export const VERSION = 1;

/** Whether a broadcast's name opts it into composition: its final segment ends in {@link SUFFIX}. */
export function isCompose(path: Moq.Path.Valid): boolean {
	return path.endsWith(SUFFIX);
}

const safeSchema = z.number().check(z.int(), z.gte(0), z.lte(Number.MAX_SAFE_INTEGER));
const signedSafeSchema = z.number().check(z.int(), z.gte(-Number.MAX_SAFE_INTEGER), z.lte(Number.MAX_SAFE_INTEGER));
const i8Schema = z.number().check(z.int(), z.gte(-128), z.lte(127));
const i32Schema = z.number().check(z.int(), z.gte(-0x8000_0000), z.lte(0x7fff_ffff));
const dimensionSchema = z.number().check(z.int(), z.gt(0), z.lte(0xffff_ffff));
const unitSchema = z.number().check(z.gte(0), z.lte(1));
// A duration written as unsigned safe-integer microseconds.
const microsSchema = z.pipe(
	safeSchema,
	z.transform((micros) => Duration.micros(micros)),
);

/** How a source's audio is mixed. */
export const SoundSchema = z.strictObject({
	/** Linear gain, at least zero. */
	gain: z.number().check(z.gte(0)),
	/** Whether the source is muted, keeping its gain for when it is not; defaults to `false`. */
	muted: z._default(z.boolean(), false),
	/** Stereo position from `-1` (left) to `1` (right); defaults to `0` (centered). */
	pan: z._default(z.number().check(z.gte(-1), z.lte(1)), 0),
	/** How long the source's audio is delayed in the mix, written in microseconds; defaults to zero. */
	delay: z._default(microsSchema, () => Duration.ZERO),
});

/** How a source's audio is mixed. */
export type Sound = z.output<typeof SoundSchema>;

/** A broadcast the composition draws from. Listing one subscribes to nothing. */
export const SourceSchema = z.strictObject({
	/** The source broadcast, relative to the composition broadcast; empty names the composition itself. */
	broadcast: RelativeBroadcastSchema,
	/** Signed microseconds added to the source's timestamps to place them on the composition clock; defaults to `0`. */
	offset: z._default(signedSafeSchema, 0),
	/** Adjusts the source's normal track subscription priorities, saturating at the `i8` limits; defaults to `0`. */
	priority: z._default(i8Schema, 0),
	/** Whether a viewer may turn the source off, releasing its subscriptions; defaults to `false`. */
	toggle: z._default(z.boolean(), false),
	/** How the source's audio is mixed; absent plays none of it. */
	sound: z.optional(SoundSchema),
});

/** A broadcast the composition draws from. */
export type Source = z.output<typeof SourceSchema>;

/** A width and height in pixels: a layout's canvas, or a viewer's viewport. */
export const SizeSchema = z.strictObject({
	/** Width in pixels, a positive 32-bit integer. */
	width: dimensionSchema,
	/** Height in pixels, a positive 32-bit integer. */
	height: dimensionSchema,
});

/** A width and height in pixels. */
export type Size = z.output<typeof SizeSchema>;

/** A rectangle in canvas pixels. */
export const RectSchema = z.strictObject({
	/** Left edge in canvas pixels, a signed 32-bit integer. */
	x: i32Schema,
	/** Top edge in canvas pixels, a signed 32-bit integer. */
	y: i32Schema,
	/** Width in canvas pixels, a positive 32-bit integer. */
	width: dimensionSchema,
	/** Height in canvas pixels, a positive 32-bit integer. */
	height: dimensionSchema,
});

/** A rectangle in canvas pixels. */
export type Rect = z.output<typeof RectSchema>;

/** The fraction of each edge cut away, each in `0..=1`, with opposing edges summing below 1. */
export const CropSchema = z.strictObject({
	/** Fraction cut from the left, in `0..=1`; defaults to `0`. */
	left: z._default(unitSchema, 0),
	/** Fraction cut from the right, in `0..=1`; defaults to `0`. */
	right: z._default(unitSchema, 0),
	/** Fraction cut from the top, in `0..=1`; defaults to `0`. */
	top: z._default(unitSchema, 0),
	/** Fraction cut from the bottom, in `0..=1`; defaults to `0`. */
	bottom: z._default(unitSchema, 0),
});

/** The fraction of each edge cut away. */
export type Crop = z.output<typeof CropSchema>;

/** How a transition between keyframes progresses, as the CSS easing keyword of the same name. */
export const EaseSchema = z.enum(["linear", "in", "out", "in_out"]);

/** How a transition between keyframes progresses. */
export type Ease = z.output<typeof EaseSchema>;

/**
 * A picture's pose `at` after the composition's `start` (microseconds on the wire), relative to its
 * own `rect`. Before the first keyframe and after the last, the picture holds that keyframe's pose.
 */
export const KeyframeSchema = z.strictObject({
	/** The time after the composition's `start`, written in microseconds. */
	at: microsSchema,
	/** The easing of the transition arriving at this pose; defaults to `"in_out"`. */
	ease: z._default(EaseSchema, "in_out"),
	/** Pixels added to the picture's `rect.x`; defaults to `0`. */
	x: z._default(i32Schema, 0),
	/** Pixels added to the picture's `rect.y`; defaults to `0`. */
	y: z._default(i32Schema, 0),
	/** Pixels added to the picture's `rect.width`, the sum staying positive; defaults to `0`. */
	width: z._default(i32Schema, 0),
	/** Pixels added to the picture's `rect.height`, the sum staying positive; defaults to `0`. */
	height: z._default(i32Schema, 0),
	/** The crop at this pose, replacing the picture's; absent keeps the picture's. */
	crop: z.optional(CropSchema),
	/** Multiplies the picture's opacity, in `0..=1`; defaults to `1`. */
	opacity: z._default(unitSchema, 1),
});

/** A picture's pose at one time. */
export type Keyframe = z.output<typeof KeyframeSchema>;

/** A source's video placed on a layout's canvas. */
export const PictureSchema = z.strictObject({
	/** The composition's `sources` key drawn. */
	source: z.string(),
	/** Where the picture is drawn, in canvas pixels. */
	rect: RectSchema,
	/** Whether the picture is drawn, a hidden one needing no video; defaults to `true`. */
	visible: z._default(z.boolean(), true),
	/** The fraction of each edge of the source's picture cut away; defaults to no crop. */
	crop: z._default(CropSchema, () => ({ left: 0, right: 0, top: 0, bottom: 0 })),
	/** Opacity from `0` (transparent) to `1` (opaque); defaults to `1`. */
	opacity: z._default(unitSchema, 1),
	/** Animation poses in nondecreasing `at` order; defaults to none. */
	keyframes: z._default(z.array(KeyframeSchema), () => []),
});

/** A source's video placed on a layout's canvas. */
export type Picture = z.output<typeof PictureSchema>;

/** A canvas and the pictures drawn on it, back to front. */
export const LayoutSchema = z.strictObject({
	/** The canvas the pictures are placed on, letterboxed or pillarboxed into the viewport. */
	canvas: SizeSchema,
	/** The pictures, back to front; defaults to none. */
	pictures: z._default(z.array(PictureSchema), () => []),
});

/** A canvas and the pictures drawn on it. */
export type Layout = z.output<typeof LayoutSchema>;

const shape = {
	/**
	 * The composition time that keyframe `at` times count from, written in microseconds. A
	 * mid-animation update (such as a source's drift correction) keeps the same `start`, so it does
	 * not restart animations.
	 */
	start: z.pipe(
		safeSchema,
		z.transform((micros) => Moq.Time.Timestamp.fromMicros(micros)),
	),
	/** The broadcasts the composition draws from, keyed by source ID; defaults to none. Listing one subscribes to nothing. */
	sources: z._default(
		idMapSchema<typeof SourceSchema, z.input<typeof SourceSchema>>("source", SourceSchema),
		() => ({}),
	),
	/**
	 * The alternative layouts in preference order, a viewer drawing the one `selectLayout`
	 * picks for its viewport; empty (absent on the wire) for an audio-only mix.
	 */
	layouts: z._default(z.array(LayoutSchema).check(z.minLength(1)), () => []),
};

/**
 * One state of a composition, without its `version`: its sources and the layouts placing them.
 * Parse wire JSON with {@link decode}, which checks the version first, or build a state from plain
 * numbers ({@link ComposeInput}) with this schema's `parse`.
 */
export const ComposeSchema = z.strictObject(shape);

/** One state of a composition, every default filled in. */
export type Compose = z.output<typeof ComposeSchema>;

/** A state as plain numbers (times in microseconds) with defaults optional. */
export type ComposeInput = z.input<typeof ComposeSchema>;

// Read first, since another version may reshape the rest.
const VersionSchema = z.looseObject({ version: safeSchema });

const WireSchema = z.strictObject({ version: z.literal(VERSION), ...shape }).check(
	z.superRefine((compose, ctx) => {
		// A member that failed its own schema may still be its raw input here, so check only a whole state.
		if (ctx.issues.length > 0) return;
		const problem = invalid(compose);
		if (problem) ctx.issues.push({ code: "custom", message: `invalid compose: ${problem}`, input: compose });
	}),
);

/** A `compose.json` state has a version this reader does not implement. */
export class UnsupportedVersion extends Error {
	/** The version that was read. */
	readonly version: number;

	constructor(version: number) {
		super(`unsupported compose version ${version}: upgrade to read it`);
		this.name = "UnsupportedComposeVersion";
		this.version = version;
	}
}

/** A `compose.json` track has no timescale, so its states take effect at no time. */
export class Untimed extends Error {
	constructor() {
		super("compose track must be timed");
		this.name = "UntimedCompose";
	}
}

/**
 * Decode one composition state.
 *
 * Throws {@link UnsupportedVersion} for a `version` other than {@link VERSION}, checked before
 * anything else since another version may reshape the rest, and a schema error for a malformed one.
 */
export function decode(value: unknown): Compose {
	const { version } = VersionSchema.parse(value);
	if (version !== VERSION) throw new UnsupportedVersion(version);
	const { version: _, ...compose } = WireSchema.parse(value);
	return compose;
}

/**
 * Encode a composition state as its wire JSON, every default omitted, refusing one a reader would
 * refuse. An empty `layouts` is an audio-only mix, written without `layouts`.
 */
export function encode(compose: Compose): unknown {
	const wire: Record<string, unknown> = {
		version: VERSION,
		start: Moq.Time.floorAt(compose.start, Moq.Time.Timescale.MICRO),
	};
	if (Object.keys(compose.sources).length > 0) {
		wire.sources = Object.fromEntries(
			Object.entries(compose.sources).map(([id, source]) => [id, sourceWire(source)]),
		);
	}
	if (compose.layouts.length > 0) wire.layouts = compose.layouts.map(layoutWire);
	// Read back as a reader would, so a state built by hand is refused exactly as readers refuse it.
	decode(wire);
	return wire;
}

// Why a state is refused for a picture naming no source, or a crop, keyframe order, or pose its
// members' schemas cannot see; `undefined` if it is not.
function invalid(compose: Pick<Compose, "sources" | "layouts">): string | undefined {
	for (const [index, layout] of compose.layouts.entries()) {
		for (const picture of layout.pictures) {
			if (!Object.hasOwn(compose.sources, picture.source)) {
				return `layout ${index}: picture names no source: ${picture.source}`;
			}
			if (cropInvalid(picture.crop)) return "opposing crop edges must sum below 1";
			let at = Duration.ZERO;
			for (const keyframe of picture.keyframes) {
				if (keyframe.at.lt(at)) return "keyframes must be in nondecreasing at order";
				at = keyframe.at;
				if (keyframe.crop && cropInvalid(keyframe.crop)) return "opposing crop edges must sum below 1";
				if (picture.rect.width + keyframe.width <= 0 || picture.rect.height + keyframe.height <= 0) {
					return "a keyframe's width and height must stay positive";
				}
			}
		}
	}
	return undefined;
}

function cropInvalid(crop: Crop): boolean {
	return crop.left + crop.right >= 1 || crop.top + crop.bottom >= 1;
}

// Each member at its default is omitted, as the Rust encoder writes it.
function omitDefaults(value: object, defaults: Record<string, unknown>): Record<string, unknown> {
	return Object.fromEntries(
		Object.entries(value).filter(([key, member]) => member !== undefined && member !== defaults[key]),
	);
}

function sourceWire(source: Source) {
	const wire = omitDefaults(source, { offset: 0, priority: 0, toggle: false });
	if (source.sound) {
		const { delay, ...sound } = source.sound;
		wire.sound = omitDefaults(sound, { muted: false, pan: 0 });
		if (!delay.isZero()) (wire.sound as Record<string, unknown>).delay = Math.floor(delay.asMicros());
	}
	return wire;
}

function cropWire(crop: Crop) {
	return omitDefaults(crop, { left: 0, right: 0, top: 0, bottom: 0 });
}

function keyframeWire({ at, crop, ...pose }: Keyframe) {
	const wire: Record<string, unknown> = {
		at: Math.floor(at.asMicros()),
		...omitDefaults(pose, { ease: "in_out", x: 0, y: 0, width: 0, height: 0, opacity: 1 }),
	};
	if (crop) wire.crop = cropWire(crop);
	return wire;
}

function pictureWire({ crop, keyframes, ...picture }: Picture) {
	const wire = omitDefaults(picture, { visible: true, opacity: 1 });
	const cropped = cropWire(crop);
	if (Object.keys(cropped).length > 0) wire.crop = cropped;
	if (keyframes.length > 0) wire.keyframes = keyframes.map(keyframeWire);
	return wire;
}

function layoutWire(layout: Layout) {
	const wire: Record<string, unknown> = { canvas: layout.canvas };
	if (layout.pictures.length > 0) wire.pictures = layout.pictures.map(pictureWire);
	return wire;
}
