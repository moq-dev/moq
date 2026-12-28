import * as z from "zod/mini";
import type { Shape } from "../shape.ts";
import { type RelativeBroadcast, RelativeBroadcastSchema } from "./path.ts";

/**
 * The relative prefix under which viewers may publish feedback.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const EchoSchema: z.ZodMiniType<Echo> = z.object({
	path: RelativeBroadcastSchema,
} satisfies Shape<Echo>);

/**
 * The relative prefix soliciting viewer feedback.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type Echo = {
	/** The prefix relative to the broadcast serving this catalog. */
	path: RelativeBroadcast;
};
