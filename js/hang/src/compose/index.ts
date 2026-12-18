/**
 * Composed broadcasts: the opt-in `compose.json` track (draft-lcurley-moq-compose).
 *
 * A composition places pictures and mixes sound from independent broadcasts on the composition
 * broadcast's clock. It is a timed snapshot track: each frame's timestamp is when that state takes
 * effect. Readers opt in, by caller choice or the {@link SUFFIX} on the broadcast name; a plain
 * broadcast is never probed for one. Its own `catalog.json`, if any, is a fallback for players that
 * do not composite, read by a compositing one only as the catalog of a source naming the composition
 * broadcast itself. Every time is an integer count of microseconds on the wire. The TypeScript twin
 * of `hang::compose`.
 *
 * @module
 */

export * from "./schema.ts";
export { selectLayout } from "./select.ts";
export { Consumer, type ConsumerConfig, checkResolvable, Producer, trackInfo } from "./track.ts";
