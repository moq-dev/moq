import type { WebTransportLike } from "./connection/transport.ts";
import type { Demand } from "./track.ts";

/** A send stream as {@link Egress} reads it. */
export interface Sending {
	/** The bytes handed to the stream so far. */
	readonly written: number;
	/** The bytes through its group's first frame, once that is written: what a reader needs to start on the group. */
	readonly head?: number;
	/** Its place among the session's streams, the highest sent first. */
	readonly sendOrder: number;
	/** The bytes the peer has acknowledged, or undefined when the transport cannot tell. */
	delivered(): Promise<number | undefined>;
}

/** One reading of what a session's send streams delivered, and what they still owe. */
export interface Egressed {
	/** Bytes the peer acknowledged since the session began. Only the difference between two readings means anything. */
	delivered: number;
	/** Bytes written that the peer has yet to acknowledge: queued here, crossing the path, or lost and sent again. */
	outstanding: number;
}

/** Which group of which local track a stream carries. */
export interface Carried {
	/** Undefined for a received track, whose groups nothing here could replace. */
	track: Demand | undefined;
	group: bigint;
}

/** What one session got across of a track, kept from one reading to the next. */
export interface Progress {
	/** The highest group whose first frame the peer acknowledged. */
	acked?: bigint;
	/** The group last given up as a backlog, set by whoever gave it up. */
	replaced?: bigint;
}

/** The highest group of a track still open on a session. */
export interface Newest {
	group: bigint;
	/** Its bytes the peer has yet to acknowledge. */
	outstanding: number;
	/** Whether the peer acknowledged its first frame. */
	headAcked: boolean;
	/** The bytes written behind its first frame. */
	afterHead: number;
	/** Whether an older group sent ahead of it still owes bytes, as in a backfill, so it queues behind that. */
	waiting: boolean;
	progress: Progress;
}

/** An {@link Egressed} reading, with what each track's newest open group owes of it. */
export interface Delivery extends Egressed {
	tracks: ReadonlyMap<Demand, Newest>;
}

interface Open {
	/** The bytes already counted as delivered. */
	counted: number;
	carried?: Carried;
}

/**
 * What a session's send streams have yet to deliver, which the transport's own estimate and round
 * trip never show: a browser accepts every write and queues it ahead of its congestion controller,
 * and repairs what the path drops without a word.
 */
export class Egress {
	readonly #open = new Map<Sending, Open>();
	readonly #progress = new WeakMap<Demand, Progress>();
	#delivered = 0;

	add(stream: Sending, carried?: Carried) {
		this.#open.set(stream, { counted: 0, carried });
	}

	/** The peer acknowledged the whole stream. */
	finish(stream: Sending) {
		this.#count(stream, stream.written);
		// Its first frame too, even one that ended before anything marked it.
		this.#acked(this.#open.get(stream)?.carried);
		this.#open.delete(stream);
	}

	/** Either side reset the stream, dropping whatever it held. */
	drop(stream: Sending) {
		// It may have delivered more since the last reading, which still used the link.
		void stream.delivered().then((bytes) => {
			if (bytes !== undefined) this.#count(stream, bytes);
			this.#open.delete(stream);
		});
	}

	#count(stream: Sending, bytes: number) {
		const open = this.#open.get(stream);
		if (open === undefined || bytes <= open.counted) return;
		this.#delivered += bytes - open.counted;
		open.counted = bytes;
	}

	#progressOf(track: Demand): Progress {
		let progress = this.#progress.get(track);
		if (!progress) {
			progress = {};
			this.#progress.set(track, progress);
		}
		return progress;
	}

	#acked(carried: Carried | undefined) {
		if (!carried?.track) return;
		const progress = this.#progressOf(carried.track);
		if (progress.acked === undefined || carried.group > progress.acked) progress.acked = carried.group;
	}

	/** Read every stream still owing bytes, or undefined when the transport cannot tell. */
	async read(): Promise<Delivery | undefined> {
		// A stream with nothing new since it was last counted costs no call into the transport.
		const owing = [...this.#open].filter(([stream, { counted }]) => stream.written > counted);
		const written = owing.map(([stream]) => stream.written);
		const acknowledged = await Promise.all(owing.map(([stream]) => stream.delivered()));
		let outstanding = 0;
		for (const [index, [stream]] of owing.entries()) {
			// Reset meanwhile, so it owes nothing.
			if (!this.#open.has(stream)) continue;
			const bytes = acknowledged[index];
			if (bytes === undefined) return undefined;
			this.#count(stream, bytes);
			outstanding += Math.max(0, written[index] - bytes);
		}
		return { delivered: this.#delivered, outstanding, tracks: this.#newest() };
	}

	/** The newest open group of each track, from what is counted so far. */
	#newest(): Map<Demand, Newest> {
		const tracks = new Map<Demand, Newest>();
		const orders = new Map<Demand, number>();
		for (const [{ written, head, sendOrder }, { counted, carried }] of this.#open) {
			if (!carried?.track) continue;
			const { track, group } = carried;
			const headAcked = head !== undefined && counted >= head;
			if (headAcked) this.#acked(carried);
			const outstanding = written - counted;
			const newest = tracks.get(track);
			// Subscribed twice, a track sends each group twice: judge it by the copy furthest behind.
			if (newest && (group < newest.group || (group === newest.group && outstanding <= newest.outstanding)))
				continue;
			const afterHead = head === undefined ? 0 : written - head;
			const progress = this.#progressOf(track);
			tracks.set(track, { group, outstanding, headAcked, afterHead, waiting: false, progress });
			orders.set(track, sendOrder);
		}
		for (const [{ written, sendOrder }, { counted, carried }] of this.#open) {
			if (!carried?.track || written <= counted) continue;
			const newest = tracks.get(carried.track);
			if (!newest || carried.group >= newest.group) continue;
			if (sendOrder > (orders.get(carried.track) ?? 0)) newest.waiting = true;
		}
		return tracks;
	}
}

const sessions = new WeakMap<WebTransportLike, Egress>();

/** What `quic`'s send streams owe, shared by everything opening on it. */
export function egressOf(quic: WebTransportLike): Egress {
	let egress = sessions.get(quic);
	if (!egress) {
		egress = new Egress();
		sessions.set(quic, egress);
	}
	return egress;
}
