/**
 * Per-frame container formats (timestamp plus codec bitstream): the legacy varint
 * container and LOC, with consumers and producers to read/write them.
 *
 * @module
 */

export { Consumer, type ConsumerProps, DELAY_MAX, type Delay, type Read, subscription, update } from "./consumer.ts";
/** The CTS varint container (PTS = transport timestamp + CTS). */
export * as Cts from "./cts.ts";
export type { Format } from "./format.ts";
/** The legacy varint container. */
export * as Legacy from "./legacy.ts";
/** The LOC container, built on {@link https://www.npmjs.com/package/@moq/loc | @moq/loc}'s wire encoding. */
export * as Loc from "./loc.ts";
/** The raw zero-header container (PTS = transport timestamp). */
export * as Raw from "./raw.ts";
export { JOIN, MAX_AGE, type TrackInfoOptions, trackInfo } from "./track.ts";
export * from "./types.ts";
