import type { WebTransportLike } from "./connection/transport.ts";

/** A send stream as {@link Egress} reads it. */
export interface Sending {
	/** The bytes handed to the stream so far. */
	readonly written: number;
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

/**
 * What a session's send streams have yet to deliver, which the transport's own estimate and round
 * trip never show: a browser accepts every write and queues it ahead of its congestion controller,
 * and repairs what the path drops without a word.
 */
export class Egress {
	/** Each open stream, with the bytes of it already counted as delivered. */
	readonly #open = new Map<Sending, number>();
	#delivered = 0;

	add(stream: Sending) {
		this.#open.set(stream, 0);
	}

	/** The peer acknowledged the whole stream. */
	finish(stream: Sending) {
		this.#count(stream, stream.written);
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
		const counted = this.#open.get(stream);
		if (counted === undefined || bytes <= counted) return;
		this.#open.set(stream, bytes);
		this.#delivered += bytes - counted;
	}

	/** Read every stream still owing bytes, or undefined when the transport cannot tell. */
	async read(): Promise<Egressed | undefined> {
		// A stream with nothing new since it was last counted costs no call into the transport.
		const owing = [...this.#open].filter(([stream, counted]) => stream.written > counted);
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
		return { delivered: this.#delivered, outstanding };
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
