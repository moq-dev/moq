/**
 * The part of a `WebTransport` session a link runs over. The browser's `WebTransport`, a
 * `@moq/web-transport` session, and a `@moq/qmux` `Session` all fit it without a cast, and it names
 * no DOM type.
 */
export interface Transport {
	/** Resolves once the session is established. */
	readonly ready: Promise<void>;
	/** Resolves with the code and reason the session closed with, or rejects if it failed. */
	readonly closed: Promise<CloseInfo>;
	/** The subprotocol the session negotiated: empty for none, and absent where the transport predates them. */
	readonly protocol?: string;
	/** Bidirectional streams the peer opens. */
	readonly incomingBidirectionalStreams: ReadableStream<BidirectionalStream>;
	/** Unidirectional streams the peer opens. */
	readonly incomingUnidirectionalStreams: ReadableStream<ReadableStream<Uint8Array>>;
	/** Unreliable datagrams. */
	readonly datagrams: {
		/** Datagrams received. */
		readonly readable: ReadableStream<Uint8Array>;
		/** Datagrams to send. A transport that can send needs this or `createWritable`, which is preferred. */
		readonly writable?: WritableStream<Uint8Array>;
		/** Open a queue of datagrams to send. */
		createWritable?(): WritableStream<Uint8Array>;
		/** The largest datagram that can be sent, or 0 if none can. */
		readonly maxDatagramSize: number;
	};
	/** Open a bidirectional stream. */
	createBidirectionalStream(options?: OpenOptions): Promise<BidirectionalStream>;
	/** Open a unidirectional stream. */
	createUnidirectionalStream(options?: OpenOptions): Promise<WritableStream<Uint8Array>>;
	/** Close the session, with an optional code and reason. */
	close(info?: CloseInfo): void;
}

/** Why a session closed. */
export interface CloseInfo {
	/** The application close code. */
	closeCode?: number;
	/** The application close reason. */
	reason?: string;
}

/** Both halves of a stream. */
export interface BidirectionalStream {
	/** The bytes the peer sends. */
	readonly readable: ReadableStream<Uint8Array>;
	/** The bytes sent to the peer. */
	readonly writable: WritableStream<Uint8Array>;
}

/** How to open a stream. */
export interface OpenOptions {
	/** The stream's send order, where higher values are sent first. */
	sendOrder?: number;
	/** Wait for stream credit rather than reject without it. */
	waitUntilAvailable?: boolean;
}
