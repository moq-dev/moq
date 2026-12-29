import * as z from "zod/mini";
import type { Shape } from "../shape.ts";
import { type Clock, ClockSchema } from "./clock.ts";
import { nonzeroU53Schema, type U53 } from "./integers.ts";

/**
 * The broadcast's timeline, at the catalog root's `sync`: the wall-clock time of PTS zero and how
 * often a viewer can join.
 *
 * Omitted when it holds nothing. A malformed `clock` or `interval` fails the catalog.
 */
export const TimelineSchema: z.ZodMiniType<Timeline> = z.object({
	clock: z.optional(ClockSchema),
	interval: z.optional(nonzeroU53Schema),
} satisfies Shape<Timeline>);

/** The broadcast's timeline: its clock and join interval. */
export type Timeline = {
	/** The broadcast's one continuous clock, if the publisher exposes one. */
	clock?: Clock | undefined;
	/**
	 * The promise that every audio and video track starts a group at least this often outside a
	 * pause: the longest GOP of any track, in whole milliseconds, and never zero. Fixed for the
	 * broadcast identity, since an HLS or DASH export cuts its segment grid on it and numbers every
	 * rendition's segments from it. A broadcast without one is not HLS-renderable, unless a
	 * single-writer export supplies a fallback grid.
	 */
	interval?: U53 | undefined;
};
