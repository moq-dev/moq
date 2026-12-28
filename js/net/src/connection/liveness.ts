import { Derived, type Getter, Signal } from "@moq/signals";
import type { Goaway } from "./goaway.ts";
import type { WebTransportLike } from "./transport.ts";

/**
 * Whether a session heard from its peer within its transport's stale deadline. Evidence about the
 * whole session, never one track: a quiet track on a live session stays `live`. Mirrors Rust's
 * `moq_net::transport::Liveness`.
 */
export type Liveness = "live" | "stale";

/** The part of a qmux session that probes its peer, read without loading `@moq/qmux`. */
interface Probing extends WebTransportLike {
	readonly probes: boolean;
	readonly stale: boolean;
	staleChanged(): Promise<void>;
}

function canProbe(quic: WebTransportLike): quic is Probing {
	return "probes" in quic && "stale" in quic && "staleChanged" in quic && typeof quic.staleChanged === "function";
}

/**
 * The peer's liveness on `quic`, once its transport parameters arrive, or undefined on a
 * transport that can't probe its peer: WebTransport, which has no ping, and qmux-00, which has no
 * QX_PING.
 */
export async function watch(quic: WebTransportLike): Promise<Getter<Liveness> | undefined> {
	if (!canProbe(quic)) return undefined;
	// The probe starts with the peer's parameters, which also settle the version.
	await quic.ready;
	if (!quic.probes) return undefined;

	const liveness = new Signal<Liveness>(quic.stale ? "stale" : "live");
	let closed = false;
	const end = () => {
		closed = true;
	};
	quic.closed.then(end, end);
	void (async () => {
		// The session settles `closed` before its last `staleChanged`, so this ends with it.
		while (!closed) {
			await quic.staleChanged();
			liveness.set(quic.stale ? "stale" : "live");
		}
	})();
	return liveness;
}

/**
 * Whether a session's routes rank as draining: the peer sent a GOAWAY, which lasts, or it is
 * `stale`, which clears once it is heard again. Mirrors `goaway::Draining` in rs/moq-net.
 *
 * Relays every source notification, changed or not, so a reader compares against the value it
 * last applied rather than trusting each notification to be an edge.
 *
 * @internal
 */
export function draining(goaway?: Getter<Goaway | undefined>, liveness?: Getter<Liveness>): Getter<boolean> {
	const sources: Getter<unknown>[] = [];
	if (goaway) sources.push(goaway);
	if (liveness) sources.push(liveness);
	return new Derived(sources, () => goaway?.peek() !== undefined || liveness?.peek() === "stale");
}
