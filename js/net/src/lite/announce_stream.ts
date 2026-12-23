// Lite-07: this endpoint's one unidirectional Announce Stream, on which it sends everything it
// says about discovery and routing in order: as a subscriber the edits of the prefixes it asks
// for, and as a publisher the routes and claims answering what its peer asks for.

import { Duration, sleep } from "@moq/clock";
import { peerEnded } from "../error.ts";
import { Writer } from "../stream.ts";
import { type AnnounceBroadcast, encodeAnnounceBroadcast } from "./announce.ts";
import { DataType } from "./stream.ts";
import type { Version } from "./version.ts";

// How long the peer may leave a waiting message untaken before the session closes, as
// `STALL` in rs/moq-net's route stream.
const STALL = Duration.secs(10);

/** Why the stream can carry nothing more. @internal */
export type Broken =
	/** A send failed with `err`. */
	| { kind: "failed"; err: unknown }
	/** The peer stopped reading while messages waited. */
	| { kind: "stalled" };

const streams = new WeakMap<WebTransport, AnnounceStream>();

/** A session's outgoing Announce Stream, opened with the first message it sends. @internal */
export class AnnounceStream {
	#quic: WebTransport;
	#version: Version;
	#writer?: Promise<Writer>;
	// The last write queued, which the next one follows.
	#tail: Promise<void> = Promise.resolve();
	#finished = false;
	// A claim was sent, which only this stream's FIN ends.
	#announced = false;
	#break!: (why: Broken) => void;

	/**
	 * Settles once a send failed or the peer stopped reading: what this endpoint said is lost, and
	 * the session with it. A stalled send stays pending until the session closes.
	 */
	readonly broken: Promise<Broken>;

	private constructor(quic: WebTransport, version: Version) {
		this.#quic = quic;
		this.#version = version;
		this.broken = new Promise((resolve) => {
			this.#break = resolve;
		});
	}

	/** The session's one stream, shared by the half that asks and the half that answers. */
	static of(quic: WebTransport, version: Version): AnnounceStream {
		let stream = streams.get(quic);
		if (!stream) {
			stream = new AnnounceStream(quic, version);
			streams.set(quic, stream);
		}
		return stream;
	}

	#open(): Promise<Writer> {
		this.#writer ??= (async () => {
			const writer = await Writer.open(this.#quic, { version: this.#version });
			await this.#progress(writer.u53(DataType.Announce));
			return writer;
		})();
		return this.#writer;
	}

	// Wait for the transport to take `write`, breaking the stream if that takes too long. Each write
	// has its own deadline, so only a peer that takes nothing is cut off, however long the queue.
	async #progress(write: Promise<void>): Promise<void> {
		const written = new AbortController();
		sleep(STALL, { signal: written.signal }).then(
			() => this.#break({ kind: "stalled" }),
			() => {},
		);
		try {
			await write;
		} finally {
			written.abort();
		}
	}

	/**
	 * Send `msgs` back to back, after everything sent before them, so nothing lands between a
	 * route's claims and the floor closing their batch. Rejects once the stream finished or failed.
	 */
	send(...msgs: AnnounceBroadcast[]): Promise<void> {
		if (this.#finished) return Promise.reject(new Error("the Announce Stream finished"));
		if (msgs.some((msg) => msg.status === "start")) this.#announced = true;
		const sent = this.#tail.then(async () => {
			const writer = await this.#open();
			for (const msg of msgs) await this.#progress(encodeAnnounceBroadcast(writer, msg, this.#version));
		});
		this.#tail = sent.catch((err: unknown) => this.#break({ kind: "failed", err }));
		return sent;
	}

	/**
	 * This side is leaving the session: finish the stream once everything sent is written, and
	 * wait for the peer to take it when it carried a claim the FIN ends, or to stop it as it
	 * leaves. A stream that never opened stays unopened.
	 */
	finish(): Promise<void> {
		this.#finished = true;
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
