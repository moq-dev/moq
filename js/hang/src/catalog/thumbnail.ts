import * as z from "zod/mini";
import type { Shape } from "../shape.ts";
import { compareName } from "./compare.ts";
import type { U53 } from "./integers.ts";
import { type RelativeBroadcast, RelativeBroadcastSchema } from "./path.ts";
import { countSchema, renditions } from "./section.ts";

/** A complete image per group. Readers skip media types they cannot decode. */
export const ThumbnailConfigSchema: z.ZodMiniType<ThumbnailConfig> = z.object({
	broadcast: z.optional(RelativeBroadcastSchema),
	track: z.optional(z.string()),
	mime: z.string(),
	width: countSchema,
	height: countSchema,
} satisfies Shape<ThumbnailConfig>);

/** Alternative still image sizes and formats keyed by rendition ID. */
export const ThumbnailSchema: z.ZodMiniType<Thumbnail> = z.object({
	renditions: renditions(ThumbnailConfigSchema),
} satisfies Shape<Thumbnail>);

/** The catalog's still image section. */
export type Thumbnail = {
	/** The thumbnail renditions, keyed by ID. */
	renditions: Record<string, ThumbnailConfig>;
};
/** One thumbnail track's image media type and dimensions in pixels. */
export type ThumbnailConfig = {
	/** Another broadcast publishing this track, relative to the one serving the catalog; absent means the same broadcast. */
	broadcast?: RelativeBroadcast | undefined;
	/** The track's name in its broadcast, when it differs from this entry's ID. Resolve it with `track`. */
	track?: string | undefined;
	/** The image's media type, such as `image/jpeg`. */
	mime: string;
	/** The image width in pixels. */
	width: U53;
	/** The image height in pixels. */
	height: U53;
};

/** The pixel box a still is shown in. A missing side is unconstrained. */
export type Box = {
	/** The box's width in pixels. */
	width?: number;
	/** The box's height in pixels. */
	height?: number;
};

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
