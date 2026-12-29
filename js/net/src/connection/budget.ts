import { Duration, type Instant } from "@moq/clock";
import type { Egressed } from "../egress.ts";

/**
 * The queueing delay a sender may keep on its uplink, past which it backs off: QTH, where RFC 8698
 * (NADA) has interactive media react. The path's share must show before a shallow buffer overflows,
 * since the losses that follow stall every stream.
 */
const TARGET = Duration.millis(50);

/**
 * How long a link takes to drain a keyframe from an encoder at exactly its budget: the 250 ms its rate
 * control allows. Only what is still queued well after that is a queue the budget itself built.
 */
const BURST = Duration.millis(250);

/** The least time a queue must stand to count: a keyframe's, twice over. */
const WINDOW = Duration.millis(500);

/** How long the lowest round trip stands for an empty path, as BBR's MinRTTFilterLen. */
const BASELINE = Duration.secs(10);

/** How soon a queue should drain, which sets how far below the link's rate a backoff goes. */
const DRAIN = Duration.secs(1);

/** The least of the link's rate a backoff leaves, so media keeps moving while a deep queue drains. */
const FLOOR = 0.5;

/** The share of the link's rate to resume at once drained, as Google congestion control (draft-ietf-rmcat-gcc) backs off to. */
const RESUME = 0.85;

/** The fraction a rate grows per second up to the link's last known rate, also as Google congestion control. */
const GROWTH = 0.08;

/** The least a backoff leaves in bits per second, so growth has something to start from after an outage. */
const LEAST = 64_000;

/** What the transport reported at one instant. */
export interface Reading {
	at: Instant;
	/** The congestion controller's estimate, in bits per second. */
	estimate: number;
	rtt?: Duration;
	/** What the session's streams delivered and still owe, absent where the transport cannot tell. */
	egress?: Egressed;
}

type Phase =
	/** No queue has stood yet, so the estimate is the budget. */
	| { kind: "following" }
	/** A queue stands. `link` is the media rate the uplink took, and `rate` is held below it, last cut at `since`. */
	| { kind: "draining"; rate: number; link: number; since: Instant }
	/** The queue drained. `rate` climbs back to the estimate, past `link` since `past`. */
	| { kind: "climbing"; rate: number; link: number; past?: Instant };

/**
 * The media rate one connection's senders share, held where its uplink queue drains.
 *
 * A congestion controller's estimate alone is no media budget. It counts the wire, not the media;
 * it can overshoot the link, for a moment by many times; and whatever it lets through beyond
 * the link waits in the browser's own send buffer, where the controller never sees it.
 *
 * So follow the estimate until a queue stands, then back off below what the link was really
 * taking, far enough to drain it. Then climb back, slowly until past what the link last took and
 * ever faster beyond, since a queue that stays clear there says the link recovered. The climb ends at
 * the full estimate on purpose: a sender held below it is application-limited, and its controller
 * never finds out what more the link could take.
 */
export class Budget {
	#phase: Phase = { kind: "following" };
	/** The readings a queue must stand throughout to count, oldest first. */
	#recent: Reading[] = [];
	/** Since when every reading owed something. */
	#owing?: Instant;
	/** The candidates for the lowest round trip of the last {@link BASELINE}, rising from the front. */
	#lowest: { at: Instant; rtt: Duration }[] = [];
	#limit?: number;

	/**
	 * The bytes the link takes in the last reading's round trip and the queue allowed beyond it, where that
	 * reading cut the rate because bytes waited beyond the round trip. Whatever owes more now is waiting here
	 * or lost rather than crossing the path, so giving it up frees the link. A cut on the round trip alone
	 * could be other traffic's queue, and leaves this undefined.
	 */
	get limit(): number | undefined {
		return this.#limit;
	}

	/** The bits per second to divide among the connection's senders after `reading`. */
	next(reading: Reading): number {
		const { at, estimate } = reading;
		const last = this.#recent.at(-1);
		const phase = this.#phase;
		const { queue, taken, limit, window } = this.#standing(reading);
		const waiting = limit !== undefined;
		this.#limit = undefined;
		if (queue.gt(TARGET)) {
			const draining = phase.kind === "draining" ? phase : undefined;
			// Each cut needs time to show: a whole reading window where bytes wait beyond the round trip, or the
			// time a queue should drain in. A longer round trip alone could be other traffic's queue, which
			// backing off never drains, so then keep the link's rate rather than chase our own down.
			if (!draining || at.since(draining.since).ge(waiting ? window : DRAIN)) {
				const most = phase.kind === "following" ? estimate : Math.min(estimate, phase.rate);
				// Nor is a sender that offered little proof that the link takes no more.
				const known = taken ?? Math.max(LEAST, estimate);
				const link = waiting ? known : (draining?.link ?? Math.max(known, most * FLOOR));
				const share = Math.max(FLOOR, 1 - queue.asSecs() / DRAIN.asSecs());
				const from = draining && !waiting ? draining.rate : link;
				const rate = Math.min(most, Math.max(LEAST, link * FLOOR, from * share));
				this.#phase = { kind: "draining", rate, link, since: at };
				this.#limit = limit;
			} else {
				// A backlog leaves at the link's rate, even one that a stall held back when the cut was made.
				this.#phase = { ...draining, link: Math.max(draining.link, taken ?? 0) };
			}
		} else if (phase.kind === "draining") {
			const link = Math.max(phase.link, taken ?? 0);
			this.#phase = { kind: "climbing", rate: Math.max(phase.rate, link * RESUME), link };
		} else if (phase.kind === "climbing") {
			const { link } = phase;
			const past = phase.rate < link ? undefined : (phase.past ?? at);
			const growth = past ? Math.min(1, GROWTH * 2 ** at.since(past).asSecs()) : GROWTH;
			// A page that slept through its readings learned nothing about the link meanwhile.
			const elapsed = last ? at.since(last.at).min(DRAIN).asSecs() : 0;
			// Stop at the estimate, but keep a rate it dipped below.
			const rate = Math.max(phase.rate, Math.min(estimate, phase.rate * (1 + growth * elapsed)));
			this.#phase = { kind: "climbing", rate, link, past };
		}
		return this.#phase.kind === "following" ? estimate : Math.min(estimate, Math.floor(this.#phase.rate));
	}

	/**
	 * How long the least bytes owed throughout the last `window` waited beyond an empty path, the
	 * {@link limit} where that is more than the round trip explains, and the media rate the link took
	 * meanwhile, where it shows.
	 */
	#standing(reading: Reading): { queue: Duration; taken?: number; limit?: number; window: Duration } {
		const { at, estimate, rtt, egress } = reading;
		if (rtt !== undefined && !rtt.isZero()) {
			while (this.#lowest.length > 0 && this.#lowest[this.#lowest.length - 1].rtt.ge(rtt)) this.#lowest.pop();
			this.#lowest.push({ at, rtt });
		}
		while (this.#lowest.length > 1 && at.since(this.#lowest[0].at).gt(BASELINE)) this.#lowest.shift();
		this.#owing = egress?.outstanding ? (this.#owing ?? at) : undefined;

		// Even on an empty path, a keyframe is owed for a round trip after it has drained.
		const base = this.#lowest[0]?.rtt ?? Duration.ZERO;
		const window = WINDOW.max(base.add(BURST));
		// Keep one reading at or before the window's start, so the rest span all of it.
		this.#recent.push(reading);
		while (this.#recent.length > 1 && at.since(this.#recent[1].at).ge(window)) this.#recent.shift();
		const first = this.#recent[0];
		const span = at.since(first.at);
		if (base.isZero() || span.lt(window)) return { queue: Duration.ZERO, window };

		let owed = Number.POSITIVE_INFINITY;
		let trip: Duration | undefined;
		for (const { egress, rtt } of this.#recent) {
			if (egress) owed = Math.min(owed, egress.outstanding);
			if (rtt !== undefined) trip = trip?.min(rtt) ?? rtt;
		}
		// Whoever filled the path, it wasn't a sender that owed nothing.
		if (trip === undefined || owed === 0) trip = base;

		// A standing queue keeps the link busy, so what the peer acknowledges meanwhile is all it takes: less
		// than the estimate by the framing that counts, and than what was sent by what the path dropped. But
		// what was sent as the window opened is acknowledged a round trip into it.
		let taken: number | undefined;
		if (egress && first.egress && this.#owing && at.since(this.#owing).ge(span.add(base))) {
			const delivered = ((egress.delivered - first.egress.delivered) * 8) / span.asSecs();
			taken = Math.max(LEAST, Math.min(estimate, delivered));
		}
		// By Little's law, the time a byte takes to be acknowledged, whether it waits here, on the path, or to
		// be sent again.
		const takes = taken ?? Math.max(LEAST, estimate);
		const owes = Number.isFinite(owed) ? Duration.secs((owed * 8) / takes) : trip;
		const delay = owes.max(trip);
		// Against the round trip now, since the least of the window understates a queue still growing.
		const explained = trip.max(rtt ?? trip).saturatingAdd(TARGET);
		const limit = delay.saturatingSub(trip).gt(TARGET) ? (takes * explained.asSecs()) / 8 : undefined;
		return { queue: delay.saturatingSub(base), taken, limit, window };
	}
}
