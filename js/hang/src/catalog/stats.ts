import * as z from "zod/mini";
import type { Shape } from "../shape.ts";

/** The publisher's optional media snapshot track in this broadcast. */
export const StatsSchema: z.ZodMiniType<Stats, Stats> = z.object({
	track: z.string(),
} satisfies Shape<Stats>);

/** The publisher's media snapshot track in this broadcast. */
export type Stats = {
	/** The publisher's snapshot track name. */
	track: string;
};
