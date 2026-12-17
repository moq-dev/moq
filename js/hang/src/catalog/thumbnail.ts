import * as z from "zod/mini";
import { compareName } from "./compare.ts";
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

/** The pixel box a still is shown in. A missing side is unconstrained. */
export type Box = { width?: number; height?: number };

/**
 * Choose the rendition of a `thumbnail` section to show in `box`, among those whose `mime` the
 * reader can decode.
 *
 * Takes the smallest image covering every given side, so the still is never scaled up, and the
 * largest when none covers. With no side given, every image covers, so the smallest wins. Equal
 * areas keep name order. Undefined when no rendition is decodable, including when the broadcast
 * lists none. Mirrors the Rust `Thumbnail::select`.
 */
export function select(
	renditions: Record<string, ThumbnailConfig> | undefined,
	box: Box | undefined,
	supported: (mime: string) => boolean,
): [string, ThumbnailConfig] | undefined {
	// Exact, as Rust's u64: two 32-bit sides can multiply past what a double holds exactly.
	const area = (config: ThumbnailConfig) => BigInt(config.width) * BigInt(config.height);
	const ascending = ([, l]: [string, ThumbnailConfig], [, r]: [string, ThumbnailConfig]) => {
		const [a, b] = [area(l), area(r)];
		return a < b ? -1 : a > b ? 1 : 0;
	};
	const { width, height } = box ?? {};
	const covers = (config: ThumbnailConfig) =>
		(width === undefined || config.width >= width) && (height === undefined || config.height >= height);
	// Name order first, so a stable sort keeps it among equal areas.
	const decodable = Object.entries(renditions ?? {})
		.filter(([, config]) => supported(config.mime))
		.sort(([left], [right]) => compareName(left, right));
	const covering = decodable.filter(([, config]) => covers(config));
	if (covering.length > 0) return covering.sort(ascending)[0];
	return decodable.sort((l, r) => ascending(r, l))[0];
}
