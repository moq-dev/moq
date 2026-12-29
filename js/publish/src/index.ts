/**
 * Capture media, encode it, and publish it as a broadcast.
 *
 * The JS API: compose {@link Broadcast}, a `Source`, and the `Video`/`Audio` encoders yourself.
 * For a drop-in element, import `@moq/publish/element` instead.
 *
 * @module
 */

export { type Fanout, latestFrame } from "@moq/browser/video";
/** Re-export of {@link https://www.npmjs.com/package/@moq/clock | @moq/clock}, the time units this package's signatures take. */
export * as Clock from "@moq/clock";
/** Re-export of {@link https://www.npmjs.com/package/@moq/hang | @moq/hang}, the media layer. */
export * as Hang from "@moq/hang";
/** Re-export of {@link https://www.npmjs.com/package/@moq/net | @moq/net}, the transport. */
export * as Net from "@moq/net";
/** Re-export of {@link https://www.npmjs.com/package/@moq/signals | @moq/signals}, the reactive primitives used throughout this package. */
export * as Signals from "@moq/signals";
export { assets } from "./assets.ts";
/** Audio capture and encoding. */
export * as Audio from "./audio/index.ts";
export {
	Broadcast,
	type BroadcastControls,
	type BroadcastInput,
	type BroadcastOutput,
	type BroadcastProps,
	type OnDemand,
} from "./broadcast.ts";
export type { CatalogProducer } from "./catalog.ts";
export type { Destination, DestinationInput } from "./destination.ts";
/** The page's media clock, which every timestamp this package publishes is stamped on. */
export * as MediaClock from "./media-clock.ts";
/** The local canvas preview. */
export * as Preview from "./preview.ts";
export { type Kind, Rendition, type RenditionInfo } from "./rendition.ts";
/** Capture sources: camera, microphone, screen, and file. */
export * as Source from "./source/index.ts";
/** Video capture and encoding. */
export * as Video from "./video/index.ts";

// NOTE: element is not exported from this module
// You have to import it from @moq/publish/element instead.
