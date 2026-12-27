/**
 * Media report schemas with cumulative counters and optional gauges.
 * Missing counters mean zero; parsing preserves omission.
 * @module
 */
import * as z from "zod/mini";
import { u53Schema } from "./catalog/integers.ts";
import { durationMeasurementSchema, idMapSchema, measurementSchema, toWire } from "./snapshot.ts";

/** The publisher snapshot track a broadcast names in its catalog's `stats` section. */
export const TRACK = "stats.json";

const transportKind = z.enum(["quic", "webtransport", "websocket", "tcp", "tls", "unix"]);

/** The reporting connection's transport, gauges and cumulative counters. */
export const TransportSchema = z.object({
	/** Latest round-trip time, in milliseconds on the wire. */
	rtt: durationMeasurementSchema,
	/**
	 * Latest estimated connection bitrate in the direction the reported media crosses it, in bits per
	 * second: a publisher's send rate, a viewer's receive rate.
	 */
	rate: measurementSchema,
	/** Cumulative bytes reported lost by the transport. */
	lostBytes: measurementSchema,
	/** Cumulative packets reported lost by the transport. */
	lostPackets: measurementSchema,
	/** Cumulative bytes the connection sent across every broadcast it carries. */
	sentBytes: measurementSchema,
	/** Times the sender ran out of connection credit (`MAX_DATA`) with a write waiting. */
	creditStalls: measurementSchema,
	/** Cumulative time blocked on connection credit, counting overlapping waits once, in milliseconds on the wire. */
	creditStalled: durationMeasurementSchema,
	/** The kind of transport carrying the reporting connection. Unknown future kinds are omitted. */
	transport: z.optional(z.pipe(z.nullish(z.string()), z.catch(z.optional(transportKind), undefined))),
	/** How long the reporter has run on its monotonic clock when the snapshot is taken, in milliseconds on the wire. */
	uptime: durationMeasurementSchema,
	/** Transport sample age at reporting time, in milliseconds on the wire. */
	age: durationMeasurementSchema,
});
/** Transport measurements, absent when unavailable; a measured zero remains zero. */
export type Transport = z.infer<typeof TransportSchema>;
/**
 * The link of the contribution connection feeding a broadcast, such as SRT, as its receiving end
 * measures it. Counters are cumulative over that connection.
 */
export const IngestSchema = z.object({
	/** Latest smoothed round-trip time, in milliseconds on the wire. */
	rtt: durationMeasurementSchema,
	/** Cumulative packets found missing on arrival, repaired or not. */
	lostPackets: measurementSchema,
	/** Cumulative packets received again to repair loss. */
	retransmittedPackets: measurementSchema,
	/** Cumulative packets given up on as too late, each a hole in the media. */
	droppedPackets: measurementSchema,
	/** Latest span of received media awaiting release, in milliseconds on the wire. */
	buffer: durationMeasurementSchema,
});
/** Contribution link measurements, absent when unavailable; a measured zero remains zero. */
export type Ingest = z.infer<typeof IngestSchema>;
/** Cumulative counters and target bitrate for one locally published rendition. */
export const RenditionSchema = z.object({
	/** Cumulative media frames sent. */
	frames: z.optional(u53Schema),
	/** Cumulative media payload bytes sent. */
	bytes: z.optional(u53Schema),
	/** Cumulative keyframes sent. */
	keyframes: z.optional(u53Schema),
	/** Cumulative frames skipped before sending. */
	skipped: z.optional(u53Schema),
	/** Latest target encoder bitrate in bits per second; absent when unavailable. */
	bitrate: measurementSchema,
});
/** One locally published rendition's counters and optional target bitrate. */
export type Rendition = z.infer<typeof RenditionSchema>;
/** What a publisher writes for one rendition: {@link Rendition} with plain numbers. */
export type RenditionInput = z.input<typeof RenditionSchema>;
/** One cumulative publisher report, keyed by the catalog's rendition IDs. Serialize a parsed one through {@link toJSON}. */
export const SnapshotSchema = z.looseObject({
	/** Connection measurements; unavailable fields remain absent. */
	transport: z.optional(TransportSchema),
	/** The contribution connection feeding this broadcast; absent when nothing measures one. */
	ingest: z.optional(IngestSchema),
	/** Empty entries retain a rendition ID whose counters are all zero. */
	renditions: z.optional(idMapSchema("rendition", RenditionSchema)),
});
/** One publisher report, with application or container sections flattened beside it. */
export type Snapshot = z.infer<typeof SnapshotSchema>;
/** What a publisher writes for one report: {@link Snapshot} with plain numbers, durations in milliseconds. */
export type SnapshotInput = z.input<typeof SnapshotSchema>;

/** `snapshot` as its JSON carries it, durations back in whole milliseconds, ready for `JSON.stringify`. */
export function toJSON(snapshot: Snapshot): unknown {
	return toWire(snapshot);
}
