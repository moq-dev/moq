import { Duration } from "@moq/clock";
import { type Getter, Signal } from "@moq/signals";
import { webTransportDialed } from "./browser.ts";

/**
 * How long a session may go without hearing from its peer: `stale` after `soft`, closed after
 * `hard`. Mirrors Rust's `moq_net::transport::KeepAlive`.
 *
 * The transport probes a peer that stays quiet for half of `soft`, and anything the peer sends
 * counts as hearing it, so a busy session pays nothing. Only qmux-01 and newer (the WebSocket
 * transport) can probe: WebTransport has no ping, so a connect that would use it refuses the
 * keep-alive, as does a supplied WebTransport. A session that negotiates qmux-00, which only a
 * previous release's peer does, runs without it, logging a warning. The negotiated idle timeout
 * stays in force as a backstop, closing first when `hard` is longer, and caps `soft`.
 */
export interface KeepAlive {
	/** How long the peer may go unheard before the session turns `stale`. */
	soft: Duration;
	/** How long the peer may go unheard before the session closes. */
	hard: Duration;
}

/**
 * Whether a session heard from its peer within its {@link KeepAlive}'s `soft` limit. Evidence
 * about the whole session, never one track: a quiet track on a live session stays `live`.
 */
export type Liveness = "live" | "stale";

/** The part of a qmux session that runs a keep-alive, read without loading `@moq/qmux`. */
interface Probing {
	readonly ready: Promise<void>;
	keepAlive(config: KeepAlive): void;
	readonly stale: boolean;
	staleChanged(): Promise<void>;
	readonly closed: Promise<unknown>;
}

/**
 * Refuse a keep-alive on a dial that would use WebTransport, before anything opens. A supplied
 * `transport` skips the race, and {@link start} checks that one; `webtransport.enabled: false`
 * dials only WebSocket.
 */
export function check(props: {
	keepAlive?: KeepAlive;
	transport?: unknown;
	webtransport?: { enabled?: boolean };
}): void {
	if (props.keepAlive && !props.transport && webTransportDialed(props.webtransport)) {
		throw new TypeError(
			"keepAlive cannot run here: this browser would dial WebTransport, which has no ping to probe its peer; set webtransport.enabled to false",
		);
	}
}

/**
 * Start `config` on `quic` once the peer's transport parameters arrive, returning the peer's
 * liveness, or undefined on a qmux session that cannot probe (qmux-00), which runs without it.
 *
 * @throws On a `soft` under 2 ns or longer than `hard`, or a transport that cannot probe its
 * peer, as WebTransport cannot.
 */
export async function start(quic: WebTransport, config: KeepAlive): Promise<Getter<Liveness> | undefined> {
	// Mirrors Rust, where half of a 1 ns `soft` rounds to a zero probe interval.
	if (config.soft.lt(Duration.nanos(2)) || config.soft.gt(config.hard)) {
		throw new RangeError("keep-alive needs a soft limit of at least 2 ns and no longer than its hard limit");
	}
	if (!("keepAlive" in quic)) {
		throw new Error("keep-alive needs a transport that can probe its peer, which WebTransport cannot");
	}
	const probing = quic as unknown as Probing;
	// A qmux session refuses a keep-alive until it knows the negotiated idle timeout.
	await probing.ready;
	try {
		probing.keepAlive(config);
	} catch (err) {
		// The limits are checked above, so only a previous release's peer gets here, by
		// negotiating qmux-00, which has no ping: serve it rather than refuse the session.
		console.warn("session runs without a keep-alive:", err);
		return undefined;
	}

	// An already-open session may have gone quiet past `soft`, which `keepAlive` reports at once.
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
