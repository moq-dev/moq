import type { WebTransportLike } from "../connection/transport.ts";
import { type OpenOptions, Stream } from "../stream.ts";
import type { IetfVersion } from "./version.ts";

/** How {@link Session.openBi} opens: its send order, and what gives up the wait. */
export type BiOptions = Partial<OpenOptions> & {
	signal?: AbortSignal;
	/** Fail with `StreamCredit` once the peer stops returning stream credit. */
	stall?: boolean;
};

/** Opens request streams and allocates request IDs. Implemented by {@link NativeSession}; tests substitute their own. */
export interface Session {
	/** Open a request stream, rejecting with `signal`'s reason if it aborts while the open waits. */
	openBi(options?: BiOptions): Stream | Promise<Stream>;
	acceptBi(): Promise<Stream | undefined>;
	nextRequestId(signal?: AbortSignal): Promise<bigint | undefined>;
	close(): void;
	readonly version: IetfVersion;
	/** Whether we opened the session. */
	readonly client: boolean;
}

/** A thin wrapper around WebTransport: each request gets its own bidi stream. */
export class NativeSession implements Session {
	#quic: WebTransportLike;
	// moq-transport reserves even request IDs for the client and odd for the server,
	// so the two peers' ID spaces never overlap.
	#requestId: bigint;
	readonly version: IetfVersion;
	readonly client: boolean;

	constructor(quic: WebTransportLike, version: IetfVersion, client: boolean) {
		this.#quic = quic;
		this.version = version;
		this.client = client;
		this.#requestId = client ? 0n : 1n;
	}

	async openBi(options: BiOptions = {}): Promise<Stream> {
		const { signal = new AbortController().signal, ...rest } = options;
		// Giving up leaves the line, so the stream it waited for goes to the next open.
		const stream = await Stream.tryOpen(this.#quic, { ...rest, version: this.version, signal });
		if (!stream) throw signal.reason;
		return stream;
	}

	async acceptBi(): Promise<Stream | undefined> {
		return Stream.accept(this.#quic, this.version);
	}

	async nextRequestId(signal?: AbortSignal): Promise<bigint | undefined> {
		signal?.throwIfAborted();
		const id = this.#requestId;
		this.#requestId += 2n;
		return id;
	}

	/** Closes the underlying WebTransport session. */
	close() {
		this.#quic.close();
	}
}
