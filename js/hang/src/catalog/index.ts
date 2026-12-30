/**
 * JSON catalog schema and types describing a broadcast's tracks: audio/video decoder configs for
 * WebCodecs (with AAC, Opus, and hex helpers for their fields), container format, rendition
 * layout, the `sync` section (the broadcast's `clock` and join `interval`), plus the `json` and `binary` data sections, optional `stats` and `echo` discovery, and
 * broadcasts listed in `include` without opening them.
 *
 * @module
 */

import * as audio from "./audio.ts";
import * as thumbnail from "./thumbnail.ts";
import * as video from "./video.ts";

/** AAC codec constraints and AudioSpecificConfig parsing. */
export * as Aac from "./aac.ts";
/** Opus codec constraints and `OpusHead` parsing. */
export * as Opus from "./opus.ts";

/** Audio quality ordering. */
export const Audio = { ranked: audio.ranked, rankedAt: audio.rankedAt };
/** The catalog audio section. @reexport */
export type Audio = audio.Audio;
/**
 * Video quality ordering, the orientation a rendition is shown in, and the bitrate a rendition
 * declares or typically costs for its size.
 */
export const Video = {
	ranked: video.ranked,
	rankedAt: video.rankedAt,
	orientation: video.orientation,
	expectedBitrate: video.expectedBitrate,
	typicalBitrate: video.typicalBitrate,
};
/** The catalog video section. @reexport */
export type Video = video.Video;
/** Which way a picture or viewport is longer. */
export const Orientation = { of: video.orientationOf };
/** Which side of a picture or viewport is longer. */
export type Orientation = NonNullable<ReturnType<typeof video.orientationOf>>;

export type { AudioConfig } from "./audio.ts";
export { AudioConfigSchema, AudioSchema } from "./audio.ts";
export * from "./binary.ts";
export * from "./clock.ts";
export * from "./container.ts";
export * from "./echo.ts";
export * from "./format.ts";
export { Hex } from "./hex.ts";
export * from "./include.ts";
export { type U8, type U53, u8, u53 } from "./integers.ts";
export * from "./json.ts";
export * from "./mode.ts";
export type { RelativeBroadcast } from "./path.ts";
export * from "./priority.ts";
export * from "./root.ts";
export * from "./stats.ts";
export * from "./text.ts";
/** Choosing the still to show. */
export const Thumbnail = { select: thumbnail.select };
/** The catalog's still image section. @reexport */
export type Thumbnail = thumbnail.Thumbnail;
export type { Box as ThumbnailBox, ThumbnailConfig } from "./thumbnail.ts";
export { ThumbnailConfigSchema, ThumbnailSchema } from "./thumbnail.ts";
export * from "./timeline.ts";
export * from "./track.ts";
export type { Color, Projection, VideoConfig } from "./video.ts";
export { ColorSchema, ProjectionSchema, VideoConfigSchema, VideoSchema } from "./video.ts";
export * from "./window.ts";
