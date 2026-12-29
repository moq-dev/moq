/**
 * Sliding-window JSON publishing over MoQ tracks.
 *
 * A window is an ordered run of records the publisher appends to the back of and drops from the
 * front of. Unlike the `Stream` module, which preserves a log forever in one group, and `Snapshot`,
 * which keeps only the latest value, a window keeps a bounded stretch of records and lets a reader
 * join it at any point. Interoperable on the wire with the Rust `moq_json::window`.
 *
 * The obvious alternative is an append-only log that rolls its group and re-seeds the new one with
 * the records it still holds. That breaks the reader: re-seeded records are indistinguishable from
 * new ones, so a reader that was keeping up receives them twice. This mode exists to make the
 * restatement explicit, so a reader can tell "you already have these" from "here is another one".
 *
 * The first frame of every group names the retained `offset` and a decodable `records` suffix. Its
 * optional `start` identifies the suffix when a checkpoint bound omits older records. Later frames
 * are tagged `push` and `pop` ops, positional against the group header.
 * Indices stop at `Number.MAX_SAFE_INTEGER`, matching the Rust implementation's wire domain.
 * Trimming is therefore an op, not a group boundary, so dropping a record costs one small frame
 * instead of a roll that restates the whole window.
 *
 * The publisher rolls a group when a reader asks for a fresh one, judged by the track's `refresh`: a
 * join once the ops in the open group outweigh its ratio times the header that opened it, or a
 * subscriber's `refresh()`. The {@link Producer} restates the window there. It also rolls at the frame and
 * byte caps, or when the caller cuts. A {@link Consumer} never surfaces a roll.
 * `Config.checkpointRecords` bounds the suffix repeated on each roll for a long-lived window.
 *
 * The first header delivers its records together in a `checkpoint`, even when the first write
 * happens after the reader joins. An empty header delivers no records. Each subsequent append
 * yields a `push`, even when it opens a group.
 *
 * A reader catching up sees `pop` for records that left the window, then `skip` for records it
 * missed. If the header also adds records, or adds several records at once, it delivers just the
 * unseen suffix in one checkpoint. The consumer's `at` is the header time.
 *
 * {@link Producer} and {@link Consumer} own a track: pass `{ track, ... }`. {@link Encoder} and
 * {@link Decoder} are the same logic without it, for when something else is already in charge of the
 * track.
 *
 * @module
 */

export { Consumer } from "./consumer.ts";
export { Decoder, type Event, type Group, type Span } from "./decoder.ts";
export { type Config, type Encoded, Encoder, type Pending } from "./encoder.ts";
export { Producer } from "./producer.ts";
