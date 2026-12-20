/** The wire transport a session runs over. */
export type Transport = "webtransport" | "websocket";

/**
 * The transport a live session is actually running over. The WebSocket adapter shares the
 * WebTransport shape and carries its label, so `@moq/qmux` stays a lazy chunk.
 *
 * @internal Not re-exported from the package entrypoint.
 */
export function transportOf(quic: WebTransport): Transport {
	const label = "transport" in quic ? quic.transport : undefined;
	return label === "websocket" ? label : "webtransport";
}

/**
 * The subprotocol a session negotiated, or undefined for none. The DOM lib has no `protocol`
 * yet; it is "" when none was negotiated, and undefined in a browser that predates subprotocols
 * (Firefox before 155).
 *
 * @internal
 */
export function protocolOf(quic: WebTransport): string | undefined {
	return (quic as { protocol?: string }).protocol || undefined;
}
