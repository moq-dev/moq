/**
 * CEA-608 closed captions from a `cea608` text track: {@link Decoder} turns the byte pairs of one
 * channel into a {@link Caption}, rows on the 15 x 32 grid, each a list of styled spans, and
 * {@link Feed} runs a track's frames through it into a timeline that holds each caption until the
 * playhead reaches it. Neither touches the DOM or a timer; {@link Grid} lays a caption out as elements.
 *
 * @module
 */
export * as Grid from "../grid.ts";
export * from "./decoder.ts";
export { Feed } from "./feed.ts";
