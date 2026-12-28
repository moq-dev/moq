/** The wire transport a session runs over. */
export type Transport = "webtransport" | "websocket";

/**
 * The part of a `WebTransport` session MoQ runs over. The browser's `WebTransport`, a
 * `@moq/web-transport` session, and a `@moq/qmux` `Session` all fit it without a cast, and it names
 * no DOM type, so a server needs no `"DOM"` in its `lib`.
 */
export interface WebTransportLike {
	/** Resolves once the session is established. */
	readonly ready: Promise<void>;
	/** Resolves with the code and reason the session closed with, or rejects if it failed. */
	readonly closed: Promise<{
		/** The application close code. */
		closeCode?: number;
		/** The application close reason. */
		reason?: string;
	}>;
	/** The subprotocol the session negotiated: empty for none, and absent where the transport predates them. */
	readonly protocol?: string;
	/** Bidirectional streams the peer opens. */
	readonly incomingBidirectionalStreams: ReadableStream<{
		/** The bytes the peer sends. */
		readonly readable: ReadableStream<Uint8Array>;
		/** The bytes sent to the peer. */
		readonly writable: WritableStream<Uint8Array>;
	}>;
	/** Unidirectional streams the peer opens. */
	readonly incomingUnidirectionalStreams: ReadableStream<ReadableStream<Uint8Array>>;
	/** Unreliable datagrams. */
	readonly datagrams: {
		/** Datagrams received. */
		readonly readable: ReadableStream<Uint8Array>;
		/** Datagrams to send. A transport that can send needs this or `createWritable`, which is preferred. */
		readonly writable?: WritableStream<Uint8Array>;
		/** Open a separately ranked queue of datagrams to send, one per subscription. */
		createWritable?(options?: {
			/** The queue's send order, where higher values are sent first. */
			sendOrder?: number;
		}): WritableStream<Uint8Array> & {
			/** The queue's send order, which can change while it is open. */
			sendOrder?: number;
		};
		/** The largest datagram that can be sent, or 0 if none can. */
		readonly maxDatagramSize: number;
	};
	/** Open a bidirectional stream. */
	createBidirectionalStream(options?: {
		/** The stream's send order, where higher values are sent first. */
		sendOrder?: number;
		/** Wait for stream credit rather than reject without it. */
		waitUntilAvailable?: boolean;
	}): Promise<{
		/** The bytes the peer sends. */
		readonly readable: ReadableStream<Uint8Array>;
		/** The bytes sent to the peer. */
		readonly writable: WritableStream<Uint8Array>;
	}>;
	/** Open a unidirectional stream. */
	createUnidirectionalStream(options?: {
		/** The stream's send order, where higher values are sent first. */
		sendOrder?: number;
		/** Wait for stream credit rather than reject without it. */
		waitUntilAvailable?: boolean;
	}): Promise<WritableStream<Uint8Array>>;
	/** Close the session, with an optional code and reason. */
	close(info?: {
		/** The application close code. */
		closeCode?: number;
		/** The application close reason. */
		reason?: string;
	}): void;
	/** Snapshot the W3C `WebTransportConnectionStats` counters, where the transport keeps them. */
	getStats?(): Promise<object>;
}

/**
 * The transport a live session is actually running over. The WebSocket adapter shares the
 * WebTransport shape and carries its label, so `@moq/qmux` stays a lazy chunk.
 *
 * @internal Not re-exported from the package entrypoint.
 */
export function transportOf(quic: WebTransportLike): Transport {
	const label = "transport" in quic ? quic.transport : undefined;
	return label === "websocket" ? label : "webtransport";
}

/**
 * The subprotocol a session negotiated, or undefined for none. The property is "" when none was
 * negotiated, and undefined in a browser that predates subprotocols (Firefox before 155).
 *
 * @internal
 */
export function protocolOf(quic: WebTransportLike): string | undefined {
	return quic.protocol || undefined;
}
