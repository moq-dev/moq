import { type Duration, type Instant, now, type Wall, wall } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";

/** A cumulative counter a viewer reports for each rendition it read. */
export type Counter = "frames" | "bytes" | "decoded" | "late" | "errors" | "stalls" | "stalled" | "underruns";

/**
 * What a viewer received and played of one rendition, in the shape its feedback track reports.
 * Counters are cumulative and a missing one means zero; `stalled` is in milliseconds.
 */
export type Received = Partial<Record<Counter, number>> & {
	/** The newest received media timestamp in milliseconds, and its arrival in milliseconds since the MoQ epoch. */
	arrival?: { timestamp: number; wall: number };
};

/** Local audio correction counters kept with a rendition tally, outside the wire feedback report. @internal */
export type Correction = {
	skips: number;
	trimmedMs: number;
	acceleratedMs: number;
};

/** One rendition a decoder read: its ID in the catalog of the broadcast at `path`. */
export interface Key {
	/** The catalog broadcast, which a feedback report is published for. */
	path: Moq.Path.Valid;
	/** The rendition's ID in that catalog, even when its media comes from another broadcast. */
	id: string;
}

// The most catalog broadcasts a tally keeps counters for. A switch overlaps the outgoing and
// incoming one, so a few cover it without holding every broadcast ever watched.
const MAX_BROADCASTS = 4;

/**
 * The most rendition IDs a tally keeps per catalog broadcast, so a catalog that keeps renaming its
 * renditions cannot grow it, or each report, without bound. Matches the Rust registry's limit. The
 * oldest makes way; one still counting into it starts over, which a reader treats as a reset.
 */
const MAX_RENDITIONS = 1024;

// The stall in progress, an object of its own so an older stall ending cannot clear a newer one.
type Entry = { received: Received; correction: Correction; stalling?: { start: Instant } };

/**
 * Cumulative counters per rendition, for each catalog broadcast a decoder read. The decoder counts
 * into it as frames arrive and play, and the feedback reporter reads it about once a second.
 */
export class Tally {
	#broadcasts = new Map<Moq.Path.Valid, Map<string, Entry>>();

	#entry(key: Key): Entry {
		let renditions = this.#broadcasts.get(key.path);
		if (!renditions) {
			renditions = new Map();
			this.#broadcasts.set(key.path, renditions);
			for (const path of this.#broadcasts.keys()) {
				if (this.#broadcasts.size <= MAX_BROADCASTS) break;
				this.#broadcasts.delete(path);
			}
		}
		let entry = renditions.get(key.id);
		if (!entry) {
			entry = { received: {}, correction: { skips: 0, trimmedMs: 0, acceleratedMs: 0 } };
			renditions.set(key.id, entry);
			if (renditions.size > MAX_RENDITIONS) {
				const oldest = renditions.keys().next().value;
				if (oldest !== undefined) renditions.delete(oldest);
			}
		}
		return entry;
	}

	/** Add `counts` to the rendition's counters. */
	count(key: Key, counts: Partial<Record<Counter, number>>): void {
		const received = this.#entry(key).received;
		for (const [counter, n] of Object.entries(counts) as [Counter, number][]) {
			if (n !== 0) received[counter] = (received[counter] ?? 0) + n;
		}
	}

	/** Add local audio correction counters without putting them in the wire feedback report. @internal */
	correction(key: Key, counts: Partial<Correction>): void {
		const correction = this.#entry(key).correction;
		for (const [counter, n] of Object.entries(counts) as [keyof Correction, number][]) {
			if (n !== 0) correction[counter] += n;
		}
	}

	/** Record a received frame at media `timestamp`, arriving at wall time `arrived`. */
	arrive(key: Key, timestamp: Duration, arrived: Wall): void {
		const at = Math.floor(arrived.asUnixMillis() - Catalog.MOQ_EPOCH_UNIX_MILLIS);
		// A clock before the MoQ epoch has no wire encoding, so such an arrival is never recorded.
		if (at < 0) return;
		this.#entry(key).received.arrival = { timestamp: Math.floor(timestamp.asMillis()), wall: at };
	}

	/**
	 * Count a stall that starts now, returning the function that ends it and reports how long it
	 * lasted in milliseconds. A report taken meanwhile includes the time stalled so far.
	 */
	stall(key: Key): () => number {
		const entry = this.#entry(key);
		const start = now();
		entry.received.stalls = (entry.received.stalls ?? 0) + 1;
		const stalling = { start };
		entry.stalling = stalling;
		return () => {
			const duration = elapsed(start);
			if (entry.stalling === stalling) entry.stalling = undefined;
			entry.received.stalled = (entry.received.stalled ?? 0) + duration;
			return duration;
		};
	}

	/** What was received of each rendition of the broadcast at `path`, keyed by rendition ID. */
	report(path: Moq.Path.Valid): Record<string, Received> {
		// fromEntries defines each ID as its own key, so `__proto__` keeps its counters.
		const report: [string, Received][] = [];
		for (const [id, entry] of this.#broadcasts.get(path) ?? []) {
			const received = { ...entry.received };
			if (entry.stalling !== undefined)
				received.stalled = (received.stalled ?? 0) + elapsed(entry.stalling.start);
			if (received.stalled !== undefined) received.stalled = Math.floor(received.stalled);
			if (received.arrival) received.arrival = { ...received.arrival };
			report.push([id, received]);
		}
		return Object.fromEntries(report);
	}

	/** What local audio correction counters were accumulated for each rendition. @internal */
	corrections(path: Moq.Path.Valid): Record<string, Correction> {
		return Object.fromEntries(
			[...(this.#broadcasts.get(path) ?? [])].map(([id, entry]) => [id, { ...entry.correction }]),
		);
	}
}

/** What a decoder received of each rendition in a catalog, keyed by rendition ID. */
export interface Feedback {
	/** Report what was received of the renditions in the catalog of the broadcast at `path`. */
	feedback(path: Moq.Path.Valid): Record<string, Received>;
}

/** What `sources` received of the renditions in the catalog of the broadcast at `path`, keyed by rendition ID. */
export function collect(sources: Feedback[], path: Moq.Path.Valid): Record<string, Received> {
	// Not Object.assign, which sets the prototype for an ID like `__proto__` instead of copying it.
	return Object.fromEntries(sources.flatMap((source) => Object.entries(source.feedback(path))));
}

/**
 * The wall time of a frame's monotonic ingress time, as a received frame records it before
 * reordering or decoder backpressure, so a frame read late still reports when it arrived.
 */
export function arrivedAt(arrival: Instant): Wall {
	return wall().sub(now().since(arrival));
}

// Milliseconds since `start`.
function elapsed(start: Instant): number {
	return now().since(start).asMillis();
}
