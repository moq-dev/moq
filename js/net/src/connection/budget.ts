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

/**
 * Acknowledgements that all but stopped behind bytes the path dropped. A stream counts only the bytes
 * before its first gap, so what the link carries meanwhile stays hidden, then shows all at once.
 */
type Stall = {
	/** The last reading before it, and the rate the link was taking then. */
	from: Reading & { egress: Egressed };
	rate: number;
	/** When `rate` is disproved, as everything owed at `from` would have been acknowledged at it. */
	until: Instant;
	/** The delivered total past which nothing sent during the stall is left to show. */
	hidden: number;
	/** When that total was reached, so readings since then measure the link again. */
	passed?: Instant;
};

type Phase =
	/** No queue has stood yet, so the estimate is the budget. */
	| { kind: "following" }
	/**
	 * A queue stands. `link` is the media rate the uplink took. `rate` is held below it, last cut at `since`,
	 * and raised as more of the link shows.
	 */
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
	/** The media rate the link took as of the last reading, where it showed. */
	#taken?: number;
	#stall?: Stall;

	/** The bits per second to divide among the connection's senders after `reading`. */
	next(reading: Reading): number {
		const { at, estimate } = reading;
		const last = this.#recent.at(-1);
		const phase = this.#phase;
		const { queue, taken, waiting, window } = this.#standing(reading);
		// What the link was measured to take, unlike a guess from the estimate, always earns its share.
		const least = Math.max(LEAST, (taken ?? 0) * FLOOR);
		if (queue.gt(TARGET)) {
			const draining = phase.kind === "draining" ? phase : undefined;
			// Each cut needs time to show: a whole reading window where bytes wait beyond the round trip, or the
			// time a queue should drain in. A longer round trip alone could be other traffic's queue, which
			// backing off never drains, so then keep the link's rate rather than chase our own down.
			if (!draining || at.since(draining.since).ge(waiting ? window : DRAIN)) {
				const most = phase.kind === "following" ? estimate : Math.min(estimate, Math.max(phase.rate, least));
				// Nor is a sender that offered little proof that the link takes no more.
				const known = taken ?? Math.max(LEAST, estimate);
				const link = waiting ? known : (draining?.link ?? Math.max(known, most * FLOOR));
				const share = Math.max(FLOOR, 1 - queue.asSecs() / DRAIN.asSecs());
				const from = draining && !waiting ? draining.rate : link;
				const rate = Math.min(most, Math.max(LEAST, link * FLOOR, from * share));
				this.#phase = { kind: "draining", rate, link, since: at };
			} else {
				// A backlog leaves at the link's rate, even one that a stall held back when the cut was made.
				// The first cut may have come before the link's rate showed, so raise it to match.
				const link = Math.max(draining.link, taken ?? 0);
				this.#phase = { ...draining, rate: Math.max(draining.rate, least), link };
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
	 * How long the least bytes owed throughout the last `window` waited beyond an empty path, whether that
	 * is more than the round trip explains, and the media rate the link took meanwhile, where it shows.
	 */
	#standing(reading: Reading): { queue: Duration; taken?: number; waiting: boolean; window: Duration } {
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
		this.#track(reading, window);
		if (base.isZero() || span.lt(window)) return { queue: Duration.ZERO, waiting: false, window };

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
			taken = Math.max(LEAST, Math.min(estimate, this.#unhide(delivered, reading, window)));
		}
		this.#taken = taken;
		// By Little's law, the time a byte takes to be acknowledged, whether it waits here, on the path, or to
		// be sent again.
		const owes = Number.isFinite(owed) ? Duration.secs((owed * 8) / (taken ?? Math.max(LEAST, estimate))) : trip;
		const delay = owes.max(trip);
		return { queue: delay.saturatingSub(base), taken, waiting: delay.saturatingSub(trip).gt(TARGET), window };
	}

	/** Note whether `reading`, already the last of the recent ones, starts, prolongs, or ends a {@link Stall}. */
	#track({ at, rtt, egress }: Reading, window: Duration) {
		const last = this.#recent.at(-2);
		if (!egress || !last?.egress) {
			this.#stall = undefined;
			return;
		}
		const delivered = (egress.delivered - last.egress.delivered) * 8;
		const hidden = egress.delivered + egress.outstanding;
		if (last.egress.outstanding > 0 && egress.outstanding > 0 && delivered < LEAST * at.since(last.at).asSecs()) {
			if (this.#stall) {
				// Prolonged, but no later disproved, so a link that really slowed cannot hold its old rate for good.
				this.#stall = { ...this.#stall, hidden, passed: undefined };
			} else if (this.#taken !== undefined && this.#taken > LEAST) {
				const rate = this.#taken;
				const drained = Duration.secs((last.egress.outstanding * 8) / rate).add(last.rtt ?? Duration.ZERO);
				const from = { ...last, egress: last.egress };
				this.#stall = { from, rate, until: last.at.saturatingAdd(drained), hidden };
			}
		} else if (this.#stall && !this.#stall.passed && egress.delivered >= this.#stall.hidden) {
			this.#stall = { ...this.#stall, passed: at };
		} else if (this.#stall?.passed && at.since(this.#stall.passed).ge(window)) {
			this.#stall = undefined;
		}
		// Not even a round trip was measured for a whole window, so the path is down rather than hiding bytes.
		const dead = this.#recent.every(
			(past) => past.egress?.delivered === egress.delivered && past.rtt?.eq(rtt ?? Duration.ZERO),
		);
		if (this.#stall && dead) this.#stall = { ...this.#stall, until: at };
	}

	/** The bits per second the link took, given that `delivered` were acknowledged over the last window. */
	#unhide(delivered: number, { at, egress }: Reading, window: Duration): number {
		if (!this.#stall || !egress) return delivered;
		const { from, rate, until } = this.#stall;
		// Counted from before the stall, what it hid and then showed is never more than the link carried.
		const span = at.since(from.at);
		const average = span.lt(window) ? 0 : ((egress.delivered - from.egress.delivered) * 8) / span.asSecs();
		return until.since(at).isZero() ? Math.min(delivered, average) : Math.max(rate, average);
	}
}
