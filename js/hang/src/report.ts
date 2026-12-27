/**
 * The track a media report rides on: a publisher's stats or a viewer's feedback.
 * @module
 */

import { Duration, type Instant, now } from "@moq/clock";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import type * as z from "zod/mini";
import { toWire } from "./snapshot.ts";
import type { SnapshotInput, Transport } from "./stats.ts";

/** How often a reporter writes: about once a second, as the hang draft asks. */
export const INTERVAL = Duration.secs(1);

/** Which way the reported media crosses the connection: a publisher sends, a viewer receives. */
export type Direction = "send" | "receive";

/**
 * Connection measurements for a report of media crossing the connection in `direction`, in wire
 * units. The rate is the estimate in that direction: the transport's send rate, or the peer's PROBE
 * estimate of what it sends us. Only a sender reports its sent bytes, which its readers need to grade
 * the counters.
 */
export function transport(
	direction: Direction,
	started: Instant,
	probe?: Moq.Connection.Probe,
	sample?: Moq.Connection.Sample,
	transport?: Transport["transport"],
): SnapshotInput["transport"] {
	const time = now();
	const send = direction === "send";
	const rate = send ? sample?.estimatedSendRate : probe?.estimatedRecvRate;
	return {
		uptime: Math.floor(time.since(started).asMillis()),
		rtt: probe?.rtt && Math.floor(probe.rtt.asMillis()),
		age: sample && Math.floor(time.since(sample.at).asMillis()),
		sentBytes: send ? sample?.bytesSent : undefined,
		lostBytes: sample?.bytesLost,
		lostPackets: sample?.packetsLost,
		creditStalls: sample?.creditStalls,
		creditStalled: sample?.creditStalled && Math.floor(sample.creditStalled.asMillis()),
		rate: rate === undefined ? undefined : Math.floor(rate),
		transport,
	};
}

// Below every media track, so a report never delays the media it describes.
const PRIORITY = -128;

// Deltas compress against the snapshot in their group, and a joiner asks for a fresh group once
// they outweigh eight snapshots. Matches the Rust CLI's report tracks.
const REFRESH = { ratio: 8 };

/**
 * One compressed snapshot track, written only while someone subscribes, so an unobserved report
 * never leaves the process. It takes `@moq/net`'s zero default max age: a joiner reads only the
 * newest group, which starts with a full snapshot.
 */
export class Writer<T, I = T> {
	/** The report track. */
	readonly track: Moq.Track.Producer;

	#producer: Json.Snapshot.Producer<unknown>;
	#schema: z.ZodMiniType<T, I>;
	#closed = false;
	// The report track is scale-less, so each write names the next group key: past every group a
	// snapshot opened, while a delta carries its open group's key whatever this names.
	#key = 0n;

	/**
	 * Create `name` on `broadcast`, parsing each report with `schema` before it is written, so a
	 * publisher passes the schema's input (plain numbers) and readers get its output.
	 */
	constructor(broadcast: Moq.Broadcast.Producer, name: string, schema: z.ZodMiniType<T, I>) {
		const track = broadcast.createTrack(name, { priority: PRIORITY, compression: "deflate", refresh: REFRESH });
		if (!track) throw new Error(`the track ${name} already exists`);
		this.track = track;
		this.#producer = new Json.Snapshot.Producer<unknown>({ track: this.track });
		this.#schema = schema;
	}

	/**
	 * Publish `value` when someone subscribes (observe `track.demand().wanted` to follow that); an
	 * unchanged value writes nothing. A track that refuses a write would refuse every later one, so it
	 * is closed unfinished, and the cause only logged.
	 */
	update(value: I): void {
		if (this.#closed || !this.track.demand().wanted.peek()) return;
		try {
			// The parsed output, normalized and stripped of unknown members, back in wire units.
			this.#producer.update(toWire(this.#schema.parse(value)), Moq.Time.Timestamp.unscaled(this.#key++));
		} catch (err) {
			console.warn("a report track failed; closing it", err);
			this.#closed = true;
			this.#producer.close();
		}
	}

	/** End the track cleanly, keeping the last report for a late subscriber. Idempotent. */
	finish(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#producer.finish();
	}
}
