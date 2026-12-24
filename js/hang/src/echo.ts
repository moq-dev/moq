/**
 * Media report schemas with cumulative counters and optional gauges.
 * Missing counters mean zero; parsing preserves omission.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 * @module
 */

import { Wall } from "@moq/clock";
import type { Path } from "@moq/net";
import * as z from "zod/mini";
import { MOQ_EPOCH_UNIX_MILLIS } from "./catalog/clock.ts";
import { u53Schema } from "./catalog/integers.ts";
import { idMapSchema, millisSchema, toWire } from "./snapshot.ts";
import { TransportSchema } from "./stats.ts";

/**
 * The newest received media timestamp paired with its arrival wall time.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const ArrivalSchema = z.object({
	/** Media timestamp, in milliseconds on the wire. */
	timestamp: millisSchema,
	/** Arrival wall time, in milliseconds since the MoQ epoch on the wire. */
	wall: z.pipe(
		// Bounded so the Unix time it shifts to stays an exact integer.
		z.number().check(z.int(), z.nonnegative(), z.lte(Number.MAX_SAFE_INTEGER - MOQ_EPOCH_UNIX_MILLIS)),
		z.transform((millis) => Wall.unixMillis(MOQ_EPOCH_UNIX_MILLIS + millis)),
	),
});
/**
 * The newest received media timestamp and its wall-clock arrival.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type Arrival = z.infer<typeof ArrivalSchema>;

/**
 * Cumulative counters and latest playout measurements for one rendition.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const RenditionSchema = z.object({
	/** Cumulative media frames received. */
	frames: z.optional(u53Schema),
	/** Cumulative media payload bytes received. */
	bytes: z.optional(u53Schema),
	/** Cumulative media frames decoded. */
	decoded: z.optional(u53Schema),
	/** Cumulative frames received too late for playout. */
	late: z.optional(u53Schema),
	/** Cumulative decode errors. */
	errors: z.optional(u53Schema),
	/** Cumulative playout stalls. */
	stalls: z.optional(u53Schema),
	/** Cumulative time stalled, in milliseconds on the wire. */
	stalled: z.optional(millisSchema),
	/** Cumulative audio buffer underruns. */
	underruns: z.optional(u53Schema),
	/** The newest received media timestamp and its arrival wall time. */
	arrival: z.optional(
		z.pipe(
			z.nullable(ArrivalSchema),
			z.transform((value) => value ?? undefined),
		),
	),
});
/**
 * One rendition's delivery counters and latest playout measurements.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type Rendition = z.infer<typeof RenditionSchema>;
/**
 * What a viewer writes for one rendition: {@link Rendition} with plain numbers, durations in milliseconds and walls in milliseconds since the MoQ epoch.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type RenditionInput = z.input<typeof RenditionSchema>;
/**
 * One cumulative viewer report, keyed by the catalog's rendition IDs. Serialize a parsed one through {@link toJSON}.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const SnapshotSchema = z.looseObject({
	/** Connection measurements; unavailable fields remain absent. */
	transport: z.optional(TransportSchema),
	/** Empty entries retain a rendition ID whose counters are all zero. */
	renditions: z.optional(idMapSchema("rendition", RenditionSchema)),
});
/**
 * One viewer report, with application or container sections flattened beside it.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type Snapshot = z.infer<typeof SnapshotSchema>;
/**
 * What a viewer writes for one report: {@link Snapshot} with plain numbers, durations in milliseconds and walls in milliseconds since the MoQ epoch.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type SnapshotInput = z.input<typeof SnapshotSchema>;

/**
 * `snapshot` as its JSON carries it, durations in whole milliseconds and walls in whole milliseconds since the MoQ epoch, ready for `JSON.stringify`.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export function toJSON(snapshot: Snapshot): unknown {
	return toWire(snapshot);
}

/**
 * The suffix identifying viewer feedback broadcasts at announce time.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const SUFFIX = ".echo";
/**
 * The snapshot track carried by an echo broadcast.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const TRACK = "feedback.json";
/**
 * Whether a broadcast path identifies feedback rather than playable media.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export function isEcho(path: Path.Valid): boolean {
	return path.endsWith(SUFFIX);
}
