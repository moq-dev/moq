/**
 * Subscribe to a broadcast, decode it, and render it.
 *
 * Use {@link Player} for a complete headless pipeline, or compose {@link Broadcast}, {@link Sync},
 * and the per-track components yourself. For an element, import `@moq/watch/element` instead.
 *
 * @primaryExport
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
/** Audio rendition selection, decoding, and playback.
 * @deprecated Import `* as Audio` from `@moq/watch/audio` before 0.23.
 */
export * as Audio from "./audio/index.ts";
export * from "./broadcast.ts";
export { toHang } from "./msf.ts";
export type { PlayerInput, PlayerOutput, PlayerProps } from "./player.ts";
/** @deprecated Import `Player` from `@moq/watch/player` before 0.23. */
export { Player } from "./player.ts";
export { type Delay, type Mode, Sync, type SyncInput, type SyncOutput, type SyncProps } from "./sync.ts";
/** Caption and subtitle playback.
 * @deprecated Import `* as Text` from `@moq/watch/text` before 0.23.
 */
export * as Text from "./text/index.ts";
/** Thumbnail rendition selection and still reading.
 * @deprecated Import `* as Thumbnail` from `@moq/watch/thumbnail` before 0.23.
 */
export * as Thumbnail from "./thumbnail.ts";
/** Video rendition selection, decoding, and rendering.
 * @deprecated Import `* as Video` from `@moq/watch/video` before 0.23.
 */
export * as Video from "./video/index.ts";

// NOTE: element is not exported from this module
// You have to import it from @moq/watch/element instead.
