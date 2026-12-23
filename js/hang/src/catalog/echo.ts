import * as z from "zod/mini";
import { RelativeBroadcastSchema } from "./path.ts";

/**
 * The relative prefix under which viewers may publish feedback.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export const EchoSchema = z.object({
	/** The prefix relative to the broadcast serving this catalog. */
	path: RelativeBroadcastSchema,
});

/**
 * The relative prefix soliciting viewer feedback.
 *
 * @deprecated 0.23.0 replaces `.echo` broadcasts with `Hang.Feedback` over `LISTEN`/`PUBLISH`.
 */
export type Echo = z.infer<typeof EchoSchema>;
