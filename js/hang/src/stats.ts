/**
 * Media report schemas with cumulative counters and optional gauges.
 * Missing counters mean zero; parsing preserves omission.
 * @module
 */
import type { Duration } from "@moq/clock";
import * as z from "zod/mini";
import { type U53, u53Schema } from "./catalog/integers.ts";
import type { Shape } from "./shape.ts";
import { durationMeasurementSchema, idMapSchema, measurementSchema, toWire } from "./snapshot.ts";

/** The publisher snapshot track a broadcast names in its catalog's `stats` section. */
export const TRACK = "stats.json";

const transportKind = z.enum(["quic", "webtransport", "websocket", "tcp", "tls", "unix"]);

/** The reporting connection's transport, gauges and cumulative counters. */
export const TransportSchema: z.ZodMiniType<Transport, NonNullable<SnapshotInput["transport"]>> = z.object({
	rtt: durationMeasurementSchema,
	rate: measurementSchema,
	lostBytes: measurementSchema,
	lostPackets: measurementSchema,
	sentBytes: measurementSchema,
	creditStalls: measurementSchema,
	creditStalled: durationMeasurementSchema,
	transport: z.optional(z.pipe(z.nullish(z.string()), z.catch(z.optional(transportKind), undefined))),
	uptime: durationMeasurementSchema,
	age: durationMeasurementSchema,
} satisfies Shape<Transport>);
/** Transport measurements, absent when unavailable; a measured zero remains zero. */
export type Transport = {
	/** Latest round-trip time, in milliseconds on the wire. */
	rtt?: Duration | undefined;
	/**
	 * Latest estimated connection bitrate in the direction the reported media crosses it, in bits per
	 * second: a publisher's send rate, a viewer's receive rate.
	 */
	rate?: U53 | undefined;
	/** Cumulative bytes reported lost by the transport. */
	lostBytes?: U53 | undefined;
	/** Cumulative packets reported lost by the transport. */
	lostPackets?: U53 | undefined;
	/** Cumulative bytes the connection sent across every broadcast it carries. */
	sentBytes?: U53 | undefined;
	/** Times the sender ran out of connection credit (`MAX_DATA`) with a write waiting. */
	creditStalls?: U53 | undefined;
	/** Cumulative time blocked on connection credit, counting overlapping waits once, in milliseconds on the wire. */
	creditStalled?: Duration | undefined;
	/** The kind of transport carrying the reporting connection. Unknown future kinds are omitted. */
	transport?: "quic" | "webtransport" | "websocket" | "tcp" | "tls" | "unix" | undefined;
	/** How long the reporter has run on its monotonic clock when the snapshot is taken, in milliseconds on the wire. */
	uptime?: Duration | undefined;
	/** Transport sample age at reporting time, in milliseconds on the wire. */
	age?: Duration | undefined;
};
/**
 * The link of the contribution connection feeding a broadcast, such as SRT, as its receiving end
 * measures it. Counters are cumulative over that connection.
 */
export const IngestSchema: z.ZodMiniType<Ingest, NonNullable<SnapshotInput["ingest"]>> = z.object({
	rtt: durationMeasurementSchema,
	lostPackets: measurementSchema,
	retransmittedPackets: measurementSchema,
	droppedPackets: measurementSchema,
	buffer: durationMeasurementSchema,
} satisfies Shape<Ingest>);
/** Contribution link measurements, absent when unavailable; a measured zero remains zero. */
export type Ingest = {
	/** Latest smoothed round-trip time, in milliseconds on the wire. */
	rtt?: Duration | undefined;
	/** Cumulative packets found missing on arrival, repaired or not. */
	lostPackets?: U53 | undefined;
	/** Cumulative packets received again to repair loss. */
	retransmittedPackets?: U53 | undefined;
	/** Cumulative packets given up on as too late, each a hole in the media. */
	droppedPackets?: U53 | undefined;
	/** Latest span of received media awaiting release, in milliseconds on the wire. */
	buffer?: Duration | undefined;
};
/** Cumulative counters and target bitrate for one locally published rendition. */
export const RenditionSchema: z.ZodMiniType<Rendition, RenditionInput> = z.object({
	frames: z.optional(u53Schema),
	bytes: z.optional(u53Schema),
	keyframes: z.optional(u53Schema),
	skipped: z.optional(u53Schema),
	bitrate: measurementSchema,
} satisfies Shape<Rendition>);
/** One locally published rendition's counters and optional target bitrate. */
export type Rendition = {
	/** Cumulative media frames sent. */
	frames?: U53 | undefined;
	/** Cumulative media payload bytes sent. */
	bytes?: U53 | undefined;
	/** Cumulative keyframes sent. */
	keyframes?: U53 | undefined;
	/** Cumulative frames skipped before sending. */
	skipped?: U53 | undefined;
	/** Latest target encoder bitrate in bits per second; absent when unavailable. */
	bitrate?: U53 | undefined;
};
/** What a publisher writes for one rendition: {@link Rendition} with plain numbers. */
export type RenditionInput = {
	[K in keyof Rendition]?: number | (K extends "bitrate" ? null : never) | undefined;
};
/** One cumulative publisher report, keyed by the catalog's rendition IDs. Serialize a parsed one through {@link toJSON}. */
export const SnapshotSchema: z.ZodMiniType<Snapshot, SnapshotInput> = z.looseObject({
	transport: z.optional(TransportSchema),
	ingest: z.optional(IngestSchema),
	renditions: z.optional(idMapSchema("rendition", RenditionSchema)),
} satisfies Shape<Snapshot>);
/** One publisher report, with application or container sections flattened beside it. */
export type Snapshot = {
	[key: string]: unknown;
	/** Connection measurements; unavailable fields remain absent. */
	transport?: Transport | undefined;
	/** The contribution connection feeding this broadcast; absent when nothing measures one. */
	ingest?: Ingest | undefined;
	/** Empty entries retain a rendition ID whose counters are all zero. */
	renditions?: Record<string, Rendition> | undefined;
};
/** What a publisher writes for one report: {@link Snapshot} with plain numbers, durations in milliseconds. */
export type SnapshotInput = {
	[key: string]: unknown;
	/** Connection measurements; omit or null an unavailable field. */
	transport?: { [K in keyof Transport]?: (K extends "transport" ? string : number) | null | undefined } | undefined;
	/** The contribution connection feeding this broadcast; omit or null an unavailable field. */
	ingest?: { [K in keyof Ingest]?: number | null | undefined } | undefined;
	/** One {@link RenditionInput} per rendition ID, checked when parsed. */
	renditions?: Record<string, unknown> | undefined;
};

/** `snapshot` as its JSON carries it, durations back in whole milliseconds, ready for `JSON.stringify`. */
export function toJSON(snapshot: Snapshot): unknown {
	return toWire(snapshot);
}
