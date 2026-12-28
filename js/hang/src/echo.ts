/**
 * Media report schemas with cumulative counters and optional gauges.
 * Missing counters mean zero; parsing preserves omission.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 * @module
 */

import { type Duration, Wall } from "@moq/clock";
import type { Path } from "@moq/net";
import * as z from "zod/mini";
import { MOQ_EPOCH_UNIX_MILLIS } from "./catalog/clock.ts";
import { type U53, u53Schema } from "./catalog/integers.ts";
import type { Shape } from "./shape.ts";
import { idMapSchema, millisSchema, toWire } from "./snapshot.ts";
import { type SnapshotInput as StatsInput, type Transport, TransportSchema } from "./stats.ts";

/**
 * The newest received media timestamp paired with its arrival wall time.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const ArrivalSchema: z.ZodMiniType<Arrival, { [K in keyof Arrival]: number }> = z.object({
	timestamp: millisSchema,
	wall: z.pipe(
		// Bounded so the Unix time it shifts to stays an exact integer.
		z.number().check(z.int(), z.nonnegative(), z.lte(Number.MAX_SAFE_INTEGER - MOQ_EPOCH_UNIX_MILLIS)),
		z.transform((millis) => Wall.unixMillis(MOQ_EPOCH_UNIX_MILLIS + millis)),
	),
} satisfies Shape<Arrival>);
/**
 * The newest received media timestamp and its wall-clock arrival.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type Arrival = {
	/** Media timestamp, in milliseconds on the wire. */
	timestamp: Duration;
	/** Arrival wall time, in milliseconds since the MoQ epoch on the wire. */
	wall: Wall;
};

/**
 * Cumulative counters and latest playout measurements for one rendition.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const RenditionSchema: z.ZodMiniType<Rendition, RenditionInput> = z.object({
	frames: z.optional(u53Schema),
	bytes: z.optional(u53Schema),
	decoded: z.optional(u53Schema),
	late: z.optional(u53Schema),
	errors: z.optional(u53Schema),
	stalls: z.optional(u53Schema),
	stalled: z.optional(millisSchema),
	underruns: z.optional(u53Schema),
	arrival: z.optional(
		z.pipe(
			z.nullable(ArrivalSchema),
			z.transform((value) => value ?? undefined),
		),
	),
} satisfies Shape<Rendition>);
/**
 * One rendition's delivery counters and latest playout measurements.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type Rendition = {
	/** Cumulative media frames received. */
	frames?: U53 | undefined;
	/** Cumulative media payload bytes received. */
	bytes?: U53 | undefined;
	/** Cumulative media frames decoded. */
	decoded?: U53 | undefined;
	/** Cumulative frames received too late for playout. */
	late?: U53 | undefined;
	/** Cumulative decode errors. */
	errors?: U53 | undefined;
	/** Cumulative playout stalls. */
	stalls?: U53 | undefined;
	/** Cumulative time stalled, in milliseconds on the wire. */
	stalled?: Duration | undefined;
	/** Cumulative audio buffer underruns. */
	underruns?: U53 | undefined;
	/** The newest received media timestamp and its arrival wall time. */
	arrival?: Arrival | undefined;
};
/**
 * What a viewer writes for one rendition: {@link Rendition} with plain numbers, durations in milliseconds and walls in milliseconds since the MoQ epoch.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type RenditionInput = {
	[K in keyof Rendition]?: (K extends "arrival" ? { [T in keyof Arrival]: number } | null : number) | undefined;
};
/**
 * One cumulative viewer report, keyed by the catalog's rendition IDs. Serialize a parsed one through {@link toJSON}.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const SnapshotSchema: z.ZodMiniType<Snapshot, SnapshotInput> = z.looseObject({
	transport: z.optional(TransportSchema),
	renditions: z.optional(idMapSchema("rendition", RenditionSchema)),
} satisfies Shape<Snapshot>);
/**
 * One viewer report, with application or container sections flattened beside it.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type Snapshot = {
	[key: string]: unknown;
	/** Connection measurements; unavailable fields remain absent. */
	transport?: Transport | undefined;
	/** Empty entries retain a rendition ID whose counters are all zero. */
	renditions?: Record<string, Rendition> | undefined;
};
/**
 * What a viewer writes for one report: {@link Snapshot} with plain numbers, durations in milliseconds and walls in milliseconds since the MoQ epoch.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type SnapshotInput = {
	[key: string]: unknown;
	/** Connection measurements; omit or null an unavailable field. */
	transport?: StatsInput["transport"] | undefined;
	/** One {@link RenditionInput} per rendition ID, checked when parsed. */
	renditions?: Record<string, unknown> | undefined;
};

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
