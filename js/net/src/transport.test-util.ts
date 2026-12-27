/**
 * A {@link WebTransport} for tests that drive only a few members: each one given replaces the
 * default, and the rest leave the session open and idle. A create or stats sample the test did not
 * provide rejects naming it, and the incoming streams and datagrams never deliver.
 */
export function fakeTransport(members: Partial<WebTransport> = {}): WebTransport {
	const missing = (name: string) => () => Promise.reject(new Error(`fakeTransport: no ${name} given`));
	// Spread rather than listed inline: Bun's DOM types lack some members TypeScript's require.
	const idle = {
		ready: Promise.resolve(),
		closed: new Promise<never>(() => {}),
		protocol: "",
		congestionControl: "default" as const,
		reliability: "reliable-only" as const,
		datagrams: {
			readable: new ReadableStream(),
			writable: new WritableStream(),
			maxDatagramSize: 0,
			incomingHighWaterMark: 0,
			outgoingHighWaterMark: 0,
			incomingMaxAge: null,
			outgoingMaxAge: null,
		},
		incomingBidirectionalStreams: new ReadableStream(),
		incomingUnidirectionalStreams: new ReadableStream(),
		close: () => {},
		createBidirectionalStream: missing("createBidirectionalStream"),
		createUnidirectionalStream: missing("createUnidirectionalStream"),
		getStats: missing("getStats"),
	};
	return { ...idle, ...members };
}

/** What a transport reads from a create's options, which come through a getter it may never call. */
export function createOptions(options: unknown): { sendOrder?: number; waitUntilAvailable?: boolean } {
	const { sendOrder, waitUntilAvailable } = options as ReturnType<typeof createOptions>;
	return { sendOrder, waitUntilAvailable };
}
