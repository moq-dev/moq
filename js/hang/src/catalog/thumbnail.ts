import * as z from "zod/mini";
import { RelativeBroadcastSchema } from "./path.ts";
import { countSchema, renditions } from "./section.ts";

/** A complete image per group. Readers skip media types they cannot decode. */
export const ThumbnailConfigSchema = z.object({
	broadcast: z.optional(RelativeBroadcastSchema),
	track: z.optional(z.string()),
	mime: z.string(),
	width: countSchema,
	height: countSchema,
});

/** Alternative still image sizes and formats keyed by rendition ID. */
export const ThumbnailSchema = z.object({
	renditions: renditions(ThumbnailConfigSchema),
});

/** The catalog's still image section. */
export type Thumbnail = z.infer<typeof ThumbnailSchema>;
/** One thumbnail track's image media type and dimensions in pixels. */
export type ThumbnailConfig = z.infer<typeof ThumbnailConfigSchema>;
