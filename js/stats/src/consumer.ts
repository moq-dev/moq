import { Duration } from "@moq/clock";
import * as Json from "@moq/json";
import type { Group, Track } from "@moq/net";
import { type Broadcast, Path, type Timed } from "@moq/net";
import { race } from "@moq/signals";
import type * as z from "zod/mini";
import {
	type BucketFrame,
	BucketFrameSchema,
	type Outcome,
	OutcomeSchema,
	type PrefixFrame,
	PrefixFrameSchema,
	type PresenceFrame,
	PresenceFrameSchema,
	type TotalsFrame,
	TotalsFrameSchema,
} from "./frame.ts";
import { outcomesTrack, parseBucketTrack, prefixTrack, presenceTrack, totalsTrack } from "./track.ts";

// The readers' constructors are private; these let `Consumer` build them.
let makeReader: <T>(broadcast: Broadcast.Consumer, name: string, schema: z.ZodMiniType<T>) => Reader<T>;
let makeBucketReader: (broadcast: Broadcast.Consumer, bucket: string) => BucketReader;

/**
 * Reads one node's stats broadcast (a `<prefix>/node/<node>` announce), yielding typed frames per
 * track. A presence or prefix track is produced only while subscribed.
 */
export class Consumer {
	#broadcast: Broadcast.Consumer;

	/** Wrap a stats broadcast, such as `origin.follow(path).active`'s value. */
	constructor(broadcast: Broadcast.Consumer) {
		this.#broadcast = broadcast;
	}

	/** Subscribe to the totals track. */
	totals(): Reader<TotalsFrame> {
		return makeReader(this.#broadcast, totalsTrack(), TotalsFrameSchema);
	}

	/** Subscribe to the presence track for stats label `label`. */
	presence(label: string): Reader<PresenceFrame> {
		return makeReader(this.#broadcast, presenceTrack(label), PresenceFrameSchema);
	}

	/** Follow a label's live session outcomes on the node broadcast. */
	outcomes(label: string): OutcomeReader {
		return new OutcomeReader(this.#broadcast.track(outcomesTrack(label)));
	}

	/** Subscribe to the prefix track for broadcast prefix `path`. */
	prefix(path: string): Reader<PrefixFrame> {
		return makeReader(this.#broadcast, prefixTrack(path), PrefixFrameSchema);
	}

	/**
	 * Read bucket `bucket`, following the track listing to each new counter run. Throws for a bucket
	 * that is not a path's one spelling, which no track could ever match, like {@link presence}.
	 */
	bucket(bucket: string): BucketReader {
		return makeBucketReader(this.#broadcast, Path.from(bucket));
	}
}

/**
 * A typed reader over one snapshot track, yielding only the latest frame. Frames a slow reader
 * missed are collapsed, which is safe because the counters are cumulative.
 */
export class Reader<T> {
	#inner: Json.Snapshot.Consumer<T>;

	private constructor(broadcast: Broadcast.Consumer, name: string, schema: z.ZodMiniType<T>) {
		this.#inner = new Json.Snapshot.Consumer({ track: broadcast.track(name), schema });
	}

	static {
		makeReader = (broadcast, name, schema) => new Reader(broadcast, name, schema);
	}

	/** The next frame, or `undefined` once the track ends. */
	async next(): Promise<T | undefined> {
		return (await this.#inner.latest())?.value;
	}

	/** End the subscription. Idempotent. */
	close(): void {
		this.#inner.close();
	}
}

/** A bucket's newest frame, or the end of its run with no newer run listed yet. */
export type BucketUpdate = { kind: "frame"; frame: BucketFrame } | { kind: "ended" };

// Each pending read is tagged once, so a race that loses it adds no reaction to it, and never
// rejects, so a failure is told apart by where it came from.
type Listed = { listed: Broadcast.TracksEvent | undefined } | { listingFailed: unknown };
type Read = { read: Timed<BucketFrame> | undefined } | { readFailed: unknown };

interface Run {
	name: string;
	reader: Json.Snapshot.Consumer<BucketFrame>;
	pending?: Promise<Read>;
}

/**
 * Reads one bucket across its counter runs. Each run is its own `bucket.<epoch>.json` track, found
 * through the broadcast's track listing, and every counter in a new run starts from zero: a frame
 * whose `epoch` differs from the last one's starts a fresh series.
 */
export class BucketReader {
	#broadcast: Broadcast.Consumer;
	#bucket: string;
	#tracks: Broadcast.Tracks;
	// Reads that lost a race stay pending and are taken up by the next call, so nothing is dropped.
	#listing?: Promise<Listed>;
	#run?: Run;
	#closed = false;
	#reading: Promise<unknown> = Promise.resolve();

	private constructor(broadcast: Broadcast.Consumer, bucket: string) {
		this.#broadcast = broadcast;
		this.#bucket = bucket;
		this.#tracks = broadcast.tracks();
	}

	static {
		makeBucketReader = (broadcast, bucket) => new BucketReader(broadcast, bucket);
	}

	/**
	 * The current run's newest frame, `ended` once that run ends with no newer one listed, or
	 * `undefined` once the broadcast ends. Throws when a run's track fails, such as a frame too
	 * large to cache, and the next call waits for a newer run; throws when the listing fails, which
	 * closes the reader.
	 */
	next(): Promise<BucketUpdate | undefined> {
		// Calls run one at a time, since each one advances the shared listing and run.
		const next = this.#reading.then(() => this.#next());
		this.#reading = next.catch(() => undefined);
		return next;
	}

	async #next(): Promise<BucketUpdate | undefined> {
		for (;;) {
			if (this.#closed) return undefined;
			this.#listing ??= this.#tracks.next().then(
				(listed) => ({ listed }),
				(listingFailed: unknown) => ({ listingFailed }),
			);
			const run = this.#run;
			if (run) {
				run.pending ??= run.reader.latest().then(
					(read) => ({ read }),
					(readFailed: unknown) => ({ readFailed }),
				);
			}

			const result: Listed | Read = await (run?.pending ? race([this.#listing, run.pending]) : this.#listing);
			if (this.#closed) return undefined;

			if ("readFailed" in result || "read" in result) {
				if (!run || this.#run !== run) continue;
				run.pending = undefined;
				if ("readFailed" in result) {
					this.#end(run);
					throw result.readFailed;
				}
				if (result.read) return { kind: "frame", frame: result.read.value };
				// The run's track ended.
				this.#end(run);
				return { kind: "ended" };
			}

			this.#listing = undefined;
			if ("listingFailed" in result) {
				this.close();
				throw result.listingFailed;
			}
			const event = result.listed;
			if (!event) {
				this.close();
				return undefined;
			}
			// Buckets are tracks of groups, so a datagram track of the same name is not one.
			if (event.kind === "synced" || event.type === "datagrams") continue;
			if (event.kind === "added" && parseBucketTrack(event.name)?.bucket === this.#bucket) {
				// A newer run supersedes the current one.
				if (this.#run) this.#end(this.#run);
				const track = this.#broadcast.track(event.name);
				this.#run = {
					name: event.name,
					reader: new Json.Snapshot.Consumer({ track, schema: BucketFrameSchema }),
				};
			} else if (event.kind === "removed" && event.name === this.#run?.name) {
				this.#end(this.#run);
				return { kind: "ended" };
			}
			// A finished run is left to its reader, which yields its final frames before it ends.
		}
	}

	#end(run: Run): void {
		run.reader.close();
		if (this.#run === run) this.#run = undefined;
	}

	/** Stop reading. Idempotent. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#tracks.close();
		if (this.#run) this.#end(this.#run);
	}
}

/** Reads every stream record in order across the node's publish intervals. */
export class OutcomeReader {
	#track: Track.Ordered;
	#group?: Group.Consumer;
	#decoder = new Json.Stream.Decoder<Outcome>({ schema: OutcomeSchema });
	#reading: Promise<unknown> = Promise.resolve();
	#closed = false;

	constructor(track: Track.Consumer) {
		this.#track = track
			.subscribe({ ranges: [{ start: { live: { min: Duration.ZERO, max: null } }, order: "ascending" }] })
			.ordered();
	}

	/** Read the next record, or undefined when closed. An unknown record rejects only its own read. */
	next(): Promise<Outcome | undefined> {
		const read = this.#reading.then(() => this.#read());
		this.#reading = read.catch(() => this.close());
		return read.then((payload) => (payload === undefined ? undefined : this.#decoder.decode(payload)));
	}

	async #read(): Promise<Uint8Array | undefined> {
		while (!this.#closed) {
			if (!this.#group) {
				const group = await this.#track.nextGroup();
				if (this.#closed || !group) {
					group?.close();
					return undefined;
				}
				this.#group = group;
			}
			const frame = await this.#group.readFrame();
			if (this.#closed) return undefined;
			if (frame) return frame.payload;
			this.#group.close();
			this.#group = undefined;
		}
		return undefined;
	}

	/** Release the group and subscription, including an outstanding read. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#group?.close();
		this.#track.close();
	}
}
