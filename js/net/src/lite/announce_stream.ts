// Lite-07: this endpoint's one unidirectional Announce Stream, on which it sends everything it
// says about discovery and routing in order: as a subscriber the edits of the prefixes it asks
// for, and as a publisher the routes and claims answering what its peer asks for.

import { Duration, sleep } from "@moq/clock";
import type { WebTransportLike } from "../connection/transport.ts";
import { peerEnded } from "../error.ts";
import { Writer } from "../stream.ts";
import { type AnnounceBroadcast, encodeAnnounceBroadcast } from "./announce.ts";
import { DataType } from "./stream.ts";
import type { Version } from "./version.ts";

// How long the peer may leave a waiting message untaken before the session closes, as
// `STALL` in rs/moq-net's route stream.
const STALL = Duration.secs(10);

/**
 * The sends that may wait at once, past which the stream fails. The answering half awaits each send
 * and then sends only the difference to its latest state, and the asking half has one edit out at a
 * time, whose prefixes the peer accepts only when they fit one message. So a peer that reads leaves
 * a few waiting; one that answers edits it never read would grow the queue for as long as it stalls.
 */
export const OUTBOX = 64;

/** Why the stream can carry nothing more. @internal */
export type Broken =
	/** A send failed with `err`, or could not be made: too many already wait, or its half failed. */
	| { kind: "failed"; err: unknown }
	/** The peer stopped reading while messages waited. */
	| { kind: "stalled" };

const streams = new WeakMap<WebTransportLike, AnnounceStream>();

/** A session's outgoing Announce Stream, opened with the first message it sends. @internal */
export class AnnounceStream {
	#quic: WebTransportLike;
	#version: Version;
	#writer?: Promise<Writer>;
	// The last write queued, which the next one follows.
	#tail: Promise<void> = Promise.resolve();
	// The sends queued and not yet settled, at most OUTBOX.
	#queued = 0;
	// Why the stream takes no more sends, once it finished or broke.
	#ended?: { err: unknown };
	// A claim was sent, which only this stream's FIN ends.
	#announced = false;
	#broke!: (why: Broken) => void;

	/**
	 * Settles once a send failed or the peer stopped reading: what this endpoint said is lost, and
	 * the session with it. A stalled send stays pending until the session closes.
	 */
	readonly broken: Promise<Broken>;

	private constructor(quic: WebTransportLike, version: Version) {
		this.#quic = quic;
		this.#version = version;
		this.broken = new Promise((resolve) => {
			this.#broke = resolve;
		});
	}

	/** The session's one stream, shared by the half that asks and the half that answers. */
	static of(quic: WebTransportLike, version: Version): AnnounceStream {
		let stream = streams.get(quic);
		if (!stream) {
			stream = new AnnounceStream(quic, version);
			streams.set(quic, stream);
		}
		return stream;
	}

	#open(): Promise<Writer> {
		this.#writer ??= (async () => {
			// A peer that grants no stream credit takes nothing either.
			const writer = await this.#progress(Writer.open(this.#quic, { version: this.#version }));
			await this.#progress(writer.u53(DataType.Announce));
			return writer;
		})();
		return this.#writer;
	}

	// Wait for the transport to take `write`, breaking the stream if that takes too long. Each write
	// has its own deadline, so only a peer that takes nothing is cut off, however long the queue.
	async #progress<T>(write: Promise<T>): Promise<T> {
		const written = new AbortController();
		sleep(STALL, { signal: written.signal }).then(
			() => this.#break({ kind: "stalled" }),
			() => {},
		);
		try {
			return await write;
		} finally {
			written.abort();
		}
	}

	#break(why: Broken) {
		this.#ended ??= { err: why.kind === "failed" ? why.err : new Error("the Announce Stream stalled") };
		this.#broke(why);
	}

	/** The half answering the peer failed with `err`, so the peer would wait on it forever. */
	fail(err: unknown) {
		this.#break({ kind: "failed", err });
	}

	/**
	 * Send `msgs` back to back, after everything sent before them, so nothing lands between a
	 * route's claims and the floor closing their batch. Rejects once the stream finished or broke,
	 * and breaks it when {@link OUTBOX} sends already wait.
	 */
	send(...msgs: AnnounceBroadcast[]): Promise<void> {
		if (!this.#ended && this.#queued >= OUTBOX) this.fail(new Error("too much waits on the Announce Stream"));
		if (this.#ended) return Promise.reject(this.#ended.err);
		this.#queued++;
		if (msgs.some((msg) => msg.status === "start")) this.#announced = true;
		const sent = this.#tail.then(async () => {
			const writer = await this.#open();
			for (const msg of msgs) await this.#progress(encodeAnnounceBroadcast(writer, msg, this.#version));
		});
		this.#tail = sent.then(
			() => {
				this.#queued--;
			},
			(err: unknown) => {
				this.#queued--;
				this.fail(err);
			},
		);
		return sent;
	}

	/**
	 * This side is leaving the session: finish the stream once everything sent is written, and
	 * wait for the peer to take it when it carried a claim the FIN ends, or to stop it as it
	 * leaves. A stream that never opened stays unopened.
	 */
	finish(): Promise<void> {
		this.#ended ??= { err: new Error("the Announce Stream finished") };
		const done = this.#tail.then(async () => {
			// Read once the sends queued before finishing are written, which may have opened it.
			const opened = this.#writer;
			if (!opened) return;
			const writer = await opened;
			writer.close();
			if (!this.#announced) return;
			// A peer that stopped the stream as its session closed is leaving too: nothing is owed.
			await writer.closed.catch((err: unknown) => {
				if (!peerEnded(this.#quic, err)) throw err;
			});
		});
		this.#tail = done.catch(() => {});
		return done;
	}
}
