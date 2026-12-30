import * as z from "zod/mini";
import type { Shape } from "../shape.ts";
import { type U53, u53Schema } from "./integers.ts";
import { type Mode, ModeSchema } from "./mode.ts";
import { type RelativeBroadcast, RelativeBroadcastSchema } from "./path.ts";
import { countSchema, renditions } from "./section.ts";
import { ENTRY_VERSION } from "./version.ts";

/**
 * Schema for a single binary track: application data published as opaque payloads.
 *
 * The entry says how to read the track, so a consumer needs the track name and nothing else about
 * the application. Prefer a {@link JsonConfig} track when the payloads are JSON, so a generic
 * consumer can read them.
 *
 * A *loose* object: fields this build doesn't recognize pass through untouched, so an entry using
 * a future mode round-trips rather than losing the fields that describe it.
 */
export const BinaryConfigSchema: z.ZodMiniType<BinaryConfig> = z
	.looseObject({
		broadcast: z.optional(RelativeBroadcastSchema),
		track: z.optional(z.string()),

		mode: ModeSchema,

		mime: z.optional(z.string()),

		start: z.optional(u53Schema),
		end: z.optional(u53Schema),
		timescale: z.optional(countSchema),

		bitrate: z.optional(u53Schema),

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
	} satisfies Shape<BinaryConfig>)
	.check(
		z.refine((c) => c.end === undefined || c.start === undefined || c.end >= c.start, "track end precedes start"),
	);

/**
 * Schema for the catalog `binary` section: a map of ID to config, where the ID is the track name unless the entry sets `track`.
 *
 * Not a rendition set: entries are distinct tracks, not alternatives to choose between. Resolve
 * the track to subscribe to with `track(config, id)`.
 */
export const BinarySchema: z.ZodMiniType<Binary> = z.object({
	tracks: renditions(BinaryConfigSchema, "track", ENTRY_VERSION),
} satisfies Shape<Binary>);

/** The catalog binary section: data tracks keyed by ID. */
export type Binary = {
	/** The binary tracks, keyed by ID. */
	tracks: Record<string, BinaryConfig>;
};
/** How to read one binary track. */
export type BinaryConfig = {
	[key: string]: unknown;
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
	/** Whether the track is a latest-value blob or an append log. Always stated. */
	mode: Mode;
	/**
	 * An optional media type for each payload (e.g. "image/jpeg"). Purely descriptive:
	 * a consumer that doesn't recognize it can still read the track.
	 */
	mime?: string | undefined;
	/** Inclusive presentation start of the track's payloads, in `timescale` units. */
	start?: U53 | undefined;
	/**
	 * Exclusive presentation end of the track's payloads, in `timescale` units: what the application
	 * declared when it finished the track, since a payload has no duration.
	 */
	end?: U53 | undefined;
	/** Presentation units per second, defaulting to 1000 (milliseconds). */
	timescale?: U53 | undefined;
	/** The maximum bitrate of the track in bits per second, if known. */
	bitrate?: U53 | undefined;
	/**
	 * The largest media span the publisher hands to the transport behind a payload's timestamp, in
	 * whole milliseconds rounded up, with the same meaning as a video rendition's `jitter`.
	 */
	jitter?: U53 | undefined;
	/**
	 * How far this track's payloads persistently trail what the broadcast's other tracks already
	 * wrote, with the same meaning and encoding as a video rendition's `delay`. Only measured for
	 * payloads that carry a capture time.
	 */
	delay?: U53 | undefined;
};
