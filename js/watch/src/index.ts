/**
 * Subscribe to a broadcast, decode it, and render it.
 *
 * Use {@link Player} for a complete headless pipeline, or compose {@link Broadcast}, {@link Sync},
 * and the per-track components yourself. For an element, import `@moq/watch/element` instead.
 *
 * @module
 */

export { type Fanout, latestFrame } from "@moq/browser/video";
/** Re-export of {@link https://www.npmjs.com/package/@moq/clock | @moq/clock}, the time units this package's signatures take. */
export * as Clock from "@moq/clock";
/** Re-export of {@link https://www.npmjs.com/package/@moq/hang | @moq/hang}, the media layer. */
export * as Hang from "@moq/hang";
// Re-exported from @moq/hang so watch consumers can name the decoders' buffered output.
export type { BufferedRange, BufferedRanges } from "@moq/hang/container";
/** Re-export of {@link https://www.npmjs.com/package/@moq/msf | @moq/msf}, the catalog format accepted by {@link toHang}. */
export * as Msf from "@moq/msf";
/** Re-export of {@link https://www.npmjs.com/package/@moq/net | @moq/net}, the transport. */
export * as Net from "@moq/net";
/** Re-export of {@link https://www.npmjs.com/package/@moq/signals | @moq/signals}, the reactive primitives used throughout this package. */
export * as Signals from "@moq/signals";
export { assets } from "./assets.ts";
/** Audio rendition selection, decoding, and playback. */
export * as Audio from "./audio/index.ts";
export * from "./broadcast.ts";
export type { FromBroadcast, FromConnection, FromOrigin, Viewers } from "./from.ts";
export { toHang } from "./msf.ts";
export * from "./player.ts";
export type {
	PlayerAudioQuality,
	PlayerQuality,
	PlayerQualityEvidence,
	PlayerVideoQuality,
} from "./quality.ts";
export { type Delay, type Mode, Sync, type SyncInput, type SyncOutput, type SyncProps } from "./sync.ts";
/** Caption and subtitle playback. */
export * as Text from "./text/index.ts";
/** Thumbnail rendition selection and still reading. */
export * as Thumbnail from "./thumbnail.ts";
/** One wall-clock timeline several players share, as a camera wall. */
export {
	Timeline,
	type TimelineDelay,
	type TimelineInput,
	type TimelineProps,
	type TimelineState,
} from "./timeline.ts";
/** Video rendition selection, decoding, and rendering. */
export * as Video from "./video/index.ts";

// NOTE: element is not exported from this module
// You have to import it from @moq/watch/element instead.
