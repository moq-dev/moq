import { Duration, type Instant, now } from "@moq/clock";
import { type Delivery, egressOf } from "../egress.ts";
import type { Session } from "./session.ts";
import { transportOf, type WebTransportLike } from "./transport.ts";
/**
 * Connection statistics: what the local transport counts, and what the peer reports.
 *
 * @module
 */

/**
 * A point-in-time snapshot of the transport's counters, from `WebTransport.getStats()`.
 *
 * Pulled on demand rather than pushed: the transport has no event to subscribe to, and
 * a caller computing a rate wants to choose its own sampling instants. Snapshot twice
 * and divide by the interval you measured.
 *
 * Every field is optional. The qmux/WebSocket fallback reports only send-credit stalls. See
 * {@link Probe} for what the peer measures.
 *
 * The field names match Rust's `moq_net::session::Stats` but the counters keep each
 * stack's own semantics rather than being normalized. Notably W3C excludes
 * retransmissions and QUIC overhead from the byte counts where native QUIC includes
 * them, and counts packets where native QUIC counts datagrams.
 *
 * @public
 */
export interface Stats {
	/**
	 * Smoothed round-trip time estimate.
	 *
	 * Use {@link Probe.rtt} when the local transport omits it.
	 */
	rtt?: Duration;

	/** Minimum observed round trip over the last 60 seconds, once sampled. */
	minRtt?: Duration;

	/** Estimated send bandwidth from the congestion controller, in bits per second. */
	estimatedSendRate?: number;

	/** Times a write blocked on exhausted connection credit (MAX_DATA), including a current wait. */
	creditStalls?: number;

	/** Cumulative time blocked on MAX_DATA across all streams, counting overlapping waits once. */
	creditStalled?: Duration;

	/** Total bytes sent on streams and datagrams, excluding retransmissions and QUIC overhead. */
	bytesSent?: number;

	/** Total bytes received on streams and datagrams, including duplicates, excluding QUIC overhead. */
	bytesReceived?: number;

	/** Bytes currently declared lost. The estimate can decrease when a loss proves spurious. */
	bytesLost?: number;

	/** Total packets sent, including retransmissions. */
	packetsSent?: number;

	/** Total packets received, including duplicates. */
	packetsReceived?: number;

	/** Packets currently declared lost. The estimate can decrease when a loss proves spurious. */
	packetsLost?: number;

	/**
	 * Datagrams received for a subscription with no datagram track: one this session doesn't
	 * know, has ended, or whose answer it hasn't received. Absent on a version without datagrams:
	 * moq-transport and moq-lite before 05.
	 */
	datagramsUnrouted?: number;
}

/** Transport counters with their sampling instant. @public */
export interface Sample extends Stats {
	/** When the request for these counters began on the monotonic clock. */
	at: Instant;
}

/**
 * Estimates measured by the peer and delivered over the MoQ PROBE stream.
 *
 * Pushed rather than pulled: these arrive when the peer sends them, so they're read
 * from a signal. Empty until the first PROBE message, on versions without PROBE
 * (moq-lite-01/02, moq-transport), and again once the stream ends, so a consumer
 * never holds a stale estimate from a dead stream.
 *
 * @public
 */
export interface Probe {
	/**
	 * Round-trip time.
	 *
	 * Available on sessions whose peer reports it, even if the local transport has
	 * no stats. It includes the peer's application-layer processing time.
	 */
	rtt?: Duration;

	/** Minimum observed round trip over the last 60 seconds, once sampled. */
	minRtt?: Duration;

	/** The peer's send-rate estimate toward us, so our receive rate, in bits per second. */
	estimatedRecvRate?: number;
}

/**
 * The counters we read from `getStats()` and QMux send-credit counters.
 * TypeScript's `WebTransportConnectionStats` still omits `estimatedSendRate`,
 * `bytesSent`, and `bytesLost`.
 *
 * @internal
 */
export interface TransportStats extends Pick<Stats, "creditStalls" | "creditStalled"> {
	smoothedRtt?: number;
	windowedRtt?: Duration;
	estimatedSendRate?: number | null;
	bytesSent?: number;
	bytesReceived?: number;
	bytesLost?: number;
	packetsSent?: number;
	packetsReceived?: number;
	packetsLost?: number;
}

/** Six ten-second buckets anchored at the first measurement, as in kuic. @internal */
export class RttWindow {
	#start?: Instant;
	#buckets: { tick: number; rtt: Duration }[] = [];

	observe(rtt: Duration): Duration {
		const at = now();
		this.#start ??= at;
		const tick = Math.floor(at.since(this.#start).asSecs() / 10);
		const slot = tick % 6;
		const current = this.#buckets[slot];
		if (current?.tick === tick) current.rtt = current.rtt.min(rtt);
		else this.#buckets[slot] = { tick, rtt };

		let floor = rtt;
		for (const bucket of this.#buckets) {
			if (bucket && tick - bucket.tick < 6) floor = floor.min(bucket.rtt);
		}
		return floor;
	}
}

// Count each getStats answer once, including setup and PROBE samples. The browser's
// own minRtt is a lifetime minimum and can outlive a change of path.
const windows = new WeakMap<WebTransportLike, RttWindow>();

// Transports whose `getStats()` is a stub that measures nothing.
const stubs = new WeakSet<WebTransportLike>();

function validRtt(rtt: number | undefined): rtt is number {
	return typeof rtt === "number" && Number.isFinite(rtt) && rtt >= 0;
}

function observeRtt(quic: WebTransportLike, stats: TransportStats): TransportStats {
	if (!validRtt(stats.smoothedRtt)) {
		if (stats.smoothedRtt === undefined) return stats;
		const { smoothedRtt: _, ...rest } = stats;
		return rest;
	}
	let window = windows.get(quic);
	if (!window) {
		window = new RttWindow();
		windows.set(quic, window);
	}
	const windowedRtt = window.observe(Duration.millis(stats.smoothedRtt));
	return { ...stats, windowedRtt };
}

/**
 * Decide at setup whether `quic`'s `getStats()` measures anything. Safari's is a stub
 * whose `smoothedRtt` and counters are always 0 and whose `estimatedSendRate` is null;
 * QUIC's smoothed RTT starts at 333 ms, so a 0 RTT with no rate means nothing was
 * measured: the transport is then treated as having no `getStats()` at all. A rate
 * alongside a 0 RTT keeps the transport usable. Only this setup-time call decides, so a real RTT from a
 * later WebKit lifts the rule.
 *
 * @internal
 */
export async function inspect(quic: WebTransportLike): Promise<TransportStats | undefined> {
	const getStats = (quic as { getStats?: () => Promise<TransportStats> }).getStats;
	if (typeof getStats !== "function" || stubs.has(quic)) return;
	try {
		const stats = await getStats.call(quic);
		if (stats.smoothedRtt === 0 && stats.estimatedSendRate == null) {
			stubs.add(quic);
			return undefined;
		}
		return observeRtt(quic, stats);
	} catch {
		// A transport that can't answer now may later; `transportStats` handles the rejection.
	}
	return undefined;
}

/**
 * `quic`'s `getStats()`, or `undefined` when it has none or {@link inspect} found a stub.
 *
 * @internal
 */
export function statsOf(quic: WebTransportLike): (() => Promise<TransportStats>) | undefined {
	const getStats = (quic as { getStats?: () => Promise<TransportStats> }).getStats;
	if (typeof getStats !== "function" || stubs.has(quic)) return undefined;
	return async () => observeRtt(quic, await getStats.call(quic));
}

/**
 * Snapshot `quic` via `getStats()`, or an empty snapshot when the transport doesn't
 * implement it (older browsers), it is a stub, or the call fails.
 *
 * @internal
 */
export async function transportStats(
	quic: WebTransportLike,
	initial?: Promise<TransportStats | undefined>,
): Promise<Stats> {
	try {
		const stats = await (initial ?? statsOf(quic)?.());
		if (!stats) return {};
		return {
			rtt: validRtt(stats.smoothedRtt) ? Duration.millis(stats.smoothedRtt) : undefined,
			minRtt: stats.windowedRtt,
			estimatedSendRate: stats.estimatedSendRate ?? undefined,
			creditStalls: stats.creditStalls,
			creditStalled: stats.creditStalled,
			bytesSent: stats.bytesSent,
			bytesReceived: stats.bytesReceived,
			bytesLost: stats.bytesLost,
			packetsSent: stats.packetsSent,
			packetsReceived: stats.packetsReceived,
			packetsLost: stats.packetsLost,
		};
	} catch {
		return {};
	}
}

/**
 * Whether `quic` can report a send-rate estimate: only a WebTransport session with a
 * real `getStats()`. The WebSocket fallback reports no estimate.
 *
 * @internal
 */
export function canEstimate(quic: WebTransportLike): boolean {
	return transportOf(quic) === "webtransport" && statsOf(quic) !== undefined;
}

// Stub detection can finish after the session constructor runs.
const estimating = new WeakMap<Session, WebTransportLike>();

/** Remember the transport so estimates() can check it after inspection. @internal */
export function detect(session: Session, quic: WebTransportLike): void {
	estimating.set(session, quic);
}

/**
 * Whether `session` can report a send-rate estimate, so sampling it is worth a timer.
 *
 * @internal
 */
export function estimates(session: Session): boolean {
	const quic = estimating.get(session);
	return quic !== undefined && canEstimate(quic);
}

/** Whether `session` can provide transport counters, even without a send-rate estimate. @internal */
export function sampling(session: Session): boolean {
	const quic = estimating.get(session);
	return quic !== undefined && statsOf(quic) !== undefined;
}

/**
 * What `session`'s send streams delivered and still owe, or undefined when its transport cannot tell.
 *
 * @internal
 */
export async function egress(session: Session): Promise<Delivery | undefined> {
	const quic = estimating.get(session);
	return quic && egressOf(quic).read();
}
