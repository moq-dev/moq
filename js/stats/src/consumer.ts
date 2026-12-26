import { Duration } from "@moq/clock";
import * as Json from "@moq/json";
import type { Group, Track } from "@moq/net";
import { type Broadcast, Path } from "@moq/net";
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
	 * Read bucket `bucket`, following live counter runs. Throws for a bucket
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

type BucketState =
	| { kind: "listing"; pending?: Promise<Broadcast.TracksEvent | undefined> }
	| { kind: "reading"; reader: Json.Snapshot.Consumer<BucketFrame> }
	| { kind: "closed" };

/**
 * Reads one bucket across its counter runs. Each run is its own `bucket.<epoch>.json` track, found
 * through the broadcast's track listing, and every counter in a new run starts from zero: a frame
 * whose `epoch` differs from the last one's starts a fresh series.
 */
export class BucketReader {
	#broadcast: Broadcast.Consumer;
	#bucket: string;
	#tracks: Broadcast.Tracks;
	#state: BucketState = { kind: "listing" };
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
	 * `undefined` once the active run and listing both end. A run error ends just that run.
	 * Listing errors surface once after the active run drains. Unlisting alone does not
	 * end a subscription. If the publisher leaves it open, call close() to stop waiting.
	 * Runs that start and finish while draining may disappear before the next read.
	 */
	next(): Promise<BucketUpdate | undefined> {
		// Calls run one at a time, since each one advances the shared listing and run.
		const next = this.#reading.then(() => this.#next());
		this.#reading = next.catch(() => undefined);
		return next;
	}

	async #next(): Promise<BucketUpdate | undefined> {
		let ended = false;
		for (;;) {
			const state = this.#state;
			if (state.kind === "closed") return undefined;
			if (state.kind === "reading") {
				try {
					const frame = await state.reader.latest();
					if (this.#state !== state) return undefined;
					if (frame) return { kind: "frame", frame: frame.value };
				} catch (error) {
					if (this.#state !== state) return undefined;
					state.reader.close();
					this.#state = { kind: "listing" };
					throw error;
				}
				state.reader.close();
				this.#state = { kind: "listing" };
				ended = true;
				continue;
			}

			let event: Broadcast.TracksEvent | undefined;
			try {
				// After a run, consume ready changes before emitting ended. Keep a waiting
				// listing read for the next call so it can't swallow the next addition.
				state.pending ??= this.#tracks.next();
				const result = ended
					? await race([state.pending, Promise.resolve("ended" as const)])
					: await state.pending;
				if (this.#state !== state) return undefined;
				if (result === "ended") return { kind: "ended" };
				state.pending = undefined;
				event = result;
			} catch (error) {
				if (this.#state !== state) return undefined;
				this.close();
				throw error;
			}
			if (!event) {
				this.close();
				return undefined;
			}
			if (
				event.kind !== "added" ||
				event.type !== "track" ||
				parseBucketTrack(event.name)?.bucket !== this.#bucket
			)
				continue;
			const track = this.#broadcast.track(event.name);
			this.#state = { kind: "reading", reader: new Json.Snapshot.Consumer({ track, schema: BucketFrameSchema }) };
		}
	}

	/** Stop reading. Idempotent. */
	close(): void {
		if (this.#state.kind === "closed") return;
		if (this.#state.kind === "reading") this.#state.reader.close();
		this.#tracks.close();
		this.#state = { kind: "closed" };
	}
}

/** Reads every stream record in order across the node's publish intervals, from the latest group on. */
export class OutcomeReader {
	#track: Track.Ordered;
	// Whether the track named the latest group, which it asks for every group from. Until then it asks
	// for the latest alone.
	#joined = false;
	#group?: Group.Consumer;
	#decoder = new Json.Stream.Decoder<Outcome>({ schema: OutcomeSchema });
	#reading: Promise<unknown> = Promise.resolve();
	#closed = false;

	constructor(track: Track.Consumer) {
		this.#track = track
			.subscribe({
				ranges: [{ start: { live: { min: Duration.ZERO, max: Duration.ZERO } }, order: "ascending" }],
			})
			.ordered();
	}

	/** Read the next record, or undefined when closed. An unknown record rejects only its own read. */
	next(): Promise<Outcome | undefined> {
		const read = this.#reading.then(() => this.#read());
		this.#reading = read.catch(() => this.close());
		return read.then((payload) => (payload === undefined ? undefined : this.#decoder.decode(payload)));
	}

	async #read(): Promise<Uint8Array | undefined> {
		if (!this.#joined) {
			// Every group from here on, where a live join would skip each one superseded before it is
			// read, or reach back to those published before the join.
			const latest = await this.#track.largest();
			if (this.#closed) return undefined;
			if (latest) this.#track.update({ ranges: [{ start: latest.group, order: "ascending" }] });
			this.#joined = true;
		}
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
