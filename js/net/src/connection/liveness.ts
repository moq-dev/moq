import { type Getter, Signal } from "@moq/signals";

/**
 * Whether a session heard from its peer within twice its probe interval. Evidence about the
 * whole session, never one track: a quiet track on a live session stays `live`. Mirrors Rust's
 * `moq_net::transport::Liveness`.
 */
export type Liveness = "live" | "stale";

/** The part of a qmux session that probes its peer, read without loading `@moq/qmux`. */
interface Probing {
	readonly ready: Promise<void>;
	readonly probes: boolean;
	readonly stale: boolean;
	staleChanged(): Promise<void>;
	readonly closed: Promise<unknown>;
}

/**
 * The peer's liveness on `quic`, once its transport parameters arrive, or undefined on a
 * transport that can't probe its peer: WebTransport, which has no ping, and qmux-00, which has no
 * QX_PING.
 */
export async function watch(quic: WebTransport): Promise<Getter<Liveness> | undefined> {
	if (!("probes" in quic)) return undefined;
	const probing = quic as unknown as Probing;
	// The probe starts with the peer's parameters, which also settle the version.
	await probing.ready;
	if (!probing.probes) return undefined;

	const liveness = new Signal<Liveness>(probing.stale ? "stale" : "live");
	let closed = false;
	const end = () => {
		closed = true;
	};
	probing.closed.then(end, end);
	void (async () => {
		// The session settles `closed` before its last `staleChanged`, so this ends with it.
		while (!closed) {
			await probing.staleChanged();
			liveness.set(probing.stale ? "stale" : "live");
		}
	})();
	return liveness;
}
