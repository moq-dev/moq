/**
 * A track's standby: the evidence that the route a track reads lags another route to the same
 * broadcast. Mirrors `model::standby` in `rs/moq-net`.
 *
 * A front with standbys on keeps, for each read payload track, a metadata subscription on an
 * alternate route of its identity (see `resume.ts`). Every frame that subscription reports and the
 * copy the track reads lacks is owed from the moment it was reported; while the track has no copy
 * to compare, every reported frame is. A stall lasts from the first missing
 * report across stale group replacements, even if the next report arrives just after the drop, until
 * the copy delivers a frame or owes nothing for a full budget.
 * Only a currently owed frame can trigger a move, so silence alone never proves lag.
 *
 * When neither the standby nor the copy shows progress for its patience, or the standby's feed
 * ended or never opened, the standby reports quiet, so the front can open a fresh one, on another
 * alternate if there is one, and doubles its patience.
 *
 * @module
 */
import { Duration, type Instant, now, sleepUntil } from "@moq/clock";
import { type Dispose, race } from "@moq/signals";
import { hooks, NO_MAX_DELAY } from "./internal.ts";
import type * as Meta from "./meta.ts";
import type * as track from "./track.ts";

/** The budget a reader asking no max age, or a zero one, gets. */
export const DEFAULT_BUDGET = Duration.secs(2);

/**
 * The owed frames reported within this fraction of the budget of each other share an entry, so a
 * standby reporting frames fast costs a bounded number of entries per budget.
 */
const GRANULARITY = 64;

/**
 * At most this many owed entries are held. Past it, a newer report replaces the newest: the oldest
 * still age toward the verdict, and the newest still holds what a copy catching up owes last.
 */
const MAX_OWED = 256;

/** At most this many of the standby's open groups are read at once, the lowest let go first. */
const MAX_GROUPS = 8;

/** The most the patience doubles, so it never overflows. */
export const MAX_DOUBLINGS = 16;

/**
 * The staleness budget a lag is judged against, from the widest max age the readers ask in
 * milliseconds ({@link NO_MAX_DELAY} for no limit): {@link DEFAULT_BUDGET} for readers asking none
 * or zero.
 */
export function budget(widest: number): Duration {
	return widest === 0 || widest >= NO_MAX_DELAY ? DEFAULT_BUDGET : Duration.millis(widest);
}

/** The live edge only, as far back as `budget`: an older frame says nothing of lag. */
export function live(budget: Duration): track.Subscription {
	return { ranges: [{ start: { live: { min: null, max: budget } } }] };
}

/**
 * What a standby concluded: a frame it reported is still owed past the budget (`lagged`), or
 * neither route showed progress for the patience, or the standby has no feed (`quiet`).
 */
export type Verdict = "lagged" | "quiet";

/**
 * Frames `first..=last` of `group` the standby reported and the copy lacked, the first of them
 * reported at `at` and the last at `latest`, within the granularity of `at`.
 */
interface Owed {
	group: bigint;
	first: number;
	last: number;
	at: Instant;
	latest: Instant;
}

/** What the standby reported that the copy lacks, against the readers' budget. */
class Evidence {
	owed: Owed[] = [];
	budget: Duration;
	/** How many frames the standby reported. */
	reports = 0;
	/** Whether the copy delivered a reported frame since the verdict was last judged. */
	delivered = false;

	constructor(budget: Duration) {
		this.budget = budget;
	}

	/** When a frame reported at `at` lags. */
	due(at: Instant): Instant {
		return at.saturatingAdd(this.budget);
	}

	/** The standby reported `frame` of `group` at `at`: owed if `copy` lacks it, or if there is no copy. */
	report(copy: track.Producer | undefined, group: bigint, frame: number, at: Instant): void {
		this.reports++;
		if (copy) {
			const { lacking, delivered } = hooks.cachedDebt(copy, group, frame, frame);
			this.delivered ||= delivered;
			if (lacking === undefined || lacking > frame) return;
		}
		const window = this.budget.div(GRANULARITY);
		const last = this.owed.at(-1);
		if (last && last.group === group && last.last + 1 === frame && at.since(last.at).le(window)) {
			last.last = frame;
			last.latest = at;
			return;
		}
		if (this.owed.length >= MAX_OWED) this.owed.pop();
		this.owed.push({ group, first: frame, last: frame, at, latest: at });
	}

	/**
	 * Drop what `copy` no longer owes, noting whether it delivered any of it rather than gave it up.
	 * An entry it holds the start of keeps the rest as if all reported at its latest report, so a lag
	 * is never judged early.
	 */
	settle(copy: track.Producer): void {
		if (this.owed.length === 0) return;
		// Frames land in order, so a group lacking one entry's lacks every later entry's.
		let lacks: bigint | undefined;
		this.owed = this.owed.filter((owed) => {
			if (lacks === owed.group) return true;
			const { lacking, delivered } = hooks.cachedDebt(copy, owed.group, owed.first, owed.last);
			this.delivered ||= delivered;
			if (lacking === undefined || lacking > owed.last) return false;
			if (lacking > owed.first) {
				owed.first = lacking;
				owed.at = owed.latest;
			}
			lacks = owed.group;
			return true;
		});
	}
}

/**
 * A metadata subscription read for the frames it reports, each group as it arrives, the lowest let
 * go once more than {@link MAX_GROUPS} are open. Mirrors the Rust `standby::Feed`.
 */
export class Feed {
	#subscriber?: Meta.Subscriber;
	#open = new Set<Meta.Group>();
	#closed = false;
	/** Whether it reports nothing more: it ended, failed, closed, or never opened. */
	over: boolean;
	/** When its subscription was accepted, once {@link read} was asked to mark it. */
	since?: Instant;

	/** A feed reading `subscriber`, or none, which reports nothing. */
	constructor(subscriber: Meta.Subscriber | undefined) {
		this.#subscriber = subscriber;
		this.over = subscriber === undefined;
	}

	/** Ask for the live edge as far back as `budget`. */
	update(budget: Duration): void {
		this.#subscriber?.update(live(budget));
	}

	/**
	 * Report every header the subscription delivers, as `report(group, frame)`, until it ends,
	 * fails, or closes; with `accepted`, mark {@link since} and call it once the subscription is
	 * accepted. Runs once per feed.
	 */
	async read(report: (group: bigint, frame: number) => void, accepted?: () => void): Promise<void> {
		const feed = this.#subscriber;
		if (!feed) return;
		if (accepted) {
			void feed.info().then(
				() => {
					if (this.#closed) return;
					this.since = now();
					accepted();
				},
				() => {},
			);
		}
		const open = this.#open;
		// The drains still running, each dropped once it settles, so a feed open for hours holds only these.
		const readers = new Set<Promise<void>>();
		const drain = async (group: Meta.Group) => {
			try {
				for (;;) {
					const header = await group.nextFrame();
					if (this.#closed) return;
					if (!header) {
						// A timing publisher may list no frames, but every finished group has a first.
						if (group.index === 0) report(group.start, 0);
						return;
					}
					report(group.start, group.index - 1);
				}
			} catch {
				// A group the feed's route gave up reports nothing more.
			} finally {
				open.delete(group);
				group.close();
			}
		};
		try {
			for (;;) {
				const group = await feed.recvGroup();
				if (!group || this.#closed) {
					group?.close();
					break;
				}
				open.add(group);
				const reader = drain(group);
				readers.add(reader);
				void reader.then(() => readers.delete(reader));
				if (open.size > MAX_GROUPS) {
					let lowest: Meta.Group | undefined;
					for (const held of open) if (!lowest || held.start < lowest.start) lowest = held;
					lowest?.close();
				}
			}
		} catch {
			// The feed failed: it reports nothing more.
		}
		await Promise.all([...readers]);
		this.over = true;
	}

	/** Close the subscription and the groups it reads. Idempotent. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.over = true;
		this.#subscriber?.close();
		for (const group of this.#open) group.close();
	}
}

/** One track's standby; see the module docs. */
export class Standby {
	/** The metadata subscription it reads, until it ends, fails, or never opened. */
	#feed: Feed;
	#evidence: Evidence;
	/** How many times the patience, starting at the budget, doubled. */
	#doublings: number;
	/** When either route last showed progress, the copy's progress then, and the reports seen. */
	#progress: { at: Instant; copy?: string; reports: number };
	/** Wakes the judge on a report, a change to the copy, a budget change, or the close. */
	#wake?: () => void;
	#closed = false;
	/** Resolves once its feed's subscription is accepted; never for one with no feed. */
	readonly accepted: Promise<void>;
	#accept: () => void;

	/**
	 * A standby reading `feed`, a metadata subscription on an alternate's copy of the track
	 * (undefined while its route is still asked, or when there is none, either leaving it nothing to
	 * report), against the readers' `budget`, reporting quiet after `patience` doublings of it
	 * without progress.
	 */
	constructor(feed: Meta.Subscriber | undefined, budget: Duration, patience: number) {
		this.#feed = new Feed(feed);
		this.#evidence = new Evidence(budget);
		this.#doublings = patience;
		this.#progress = { at: now(), reports: 0 };
		const { promise, resolve } = Promise.withResolvers<void>();
		this.accepted = promise;
		this.#accept = resolve;
	}

	/**
	 * When its feed's subscription was accepted, from which it watches its route: undefined for a
	 * route that never answered, or refused, which was never watched.
	 */
	get since(): Instant | undefined {
		return this.#feed.since;
	}

	/** How long it waits for progress before reporting quiet. */
	#patience(): Duration {
		return this.#evidence.budget.mul(2 ** Math.min(this.#doublings, MAX_DOUBLINGS));
	}

	/**
	 * Resolve with a verdict, comparing what the standby reports with `copy()`, the copy the track
	 * reads now, under the readers' budget as `budget()` has it. Resolves undefined once closed. A
	 * frame keeps the time it was first reported when the budget moves. It reports quiet no sooner
	 * than `settle()`, while a sweep waits for its route to answer. Runs once per standby.
	 */
	async verdict(
		copy: () => track.Producer | undefined,
		budget: () => Duration,
		settle: () => Instant | undefined = () => undefined,
	): Promise<Verdict | undefined> {
		const reading = this.#read(copy);
		let stall: { since: Instant; cleared?: Instant } | undefined;
		let watched: { copy: track.Producer; dispose: Dispose } | undefined;
		try {
			for (;;) {
				if (this.#closed) return undefined;
				const current = budget();
				if (!current.eq(this.#evidence.budget)) {
					this.#evidence.budget = current;
					this.#feed.update(current);
				}
				const at = now();
				const floor = settle();
				const held = copy();
				if (held !== watched?.copy) {
					watched?.dispose();
					watched = held && {
						copy: held,
						// Settled as it happens: by the time the judge runs, the group may be gone.
						dispose: hooks.watchDebt(held, () => {
							const current = copy();
							if (current) this.#evidence.settle(current);
							this.#wake?.();
						}),
					};
				}
				if (held) this.#evidence.settle(held);
				const seen = { copy: held && hooks.cachedProgress(held), reports: this.#evidence.reports };
				// A delivery, of a reported frame or in the newest group, or a full budget without debt
				// ends the carried stall.
				const delivered = this.#evidence.delivered;
				this.#evidence.delivered = false;
				if (
					delivered ||
					(seen.copy !== undefined && seen.copy !== this.#progress.copy) ||
					(stall?.cleared && this.#evidence.due(stall.cleared).le(at))
				) {
					stall = undefined;
				}
				const oldest = this.#evidence.owed[0];
				let lag: Instant | undefined;
				if (oldest) {
					stall = { since: stall?.since ?? oldest.at };
					lag = this.#evidence.due(stall.since);
				} else if (stall) {
					stall.cleared ??= at;
				}
				if (lag?.le(at)) return "lagged";
				// A standby with no feed sees no progress: it reports quiet, and the front opens a
				// fresh one, no sooner than the patience it doubles each time.
				if (
					!this.#feed.over &&
					(seen.copy !== this.#progress.copy || seen.reports !== this.#progress.reports)
				) {
					this.#progress = { at, ...seen };
				} else if (
					this.#progress.at.saturatingAdd(this.#patience()).le(at) &&
					(floor === undefined || floor.le(at))
				) {
					this.#progress.at = at;
					this.#doublings++;
					return "quiet";
				}
				const patient = this.#progress.at.saturatingAdd(this.#patience());
				const quiet = floor ? patient.max(floor) : patient;
				const deadline = lag ? lag.min(quiet) : quiet;
				const timer = new AbortController();
				const woken = new Promise<void>((resolve) => {
					this.#wake = resolve;
				});
				await race([sleepUntil(deadline, { signal: timer.signal }).catch(() => {}), woken]);
				timer.abort();
				this.#wake = undefined;
			}
		} finally {
			watched?.dispose();
			this.close();
			void reading;
		}
	}

	/** Take every header the standby reports, recording each the copy lacks. */
	async #read(copy: () => track.Producer | undefined): Promise<void> {
		await this.#feed.read(
			(group, frame) => {
				this.#evidence.report(copy(), group, frame, now());
				this.#wake?.();
			},
			() => {
				// Its patience runs from the acceptance, so an accepted route gets it in full.
				this.#progress.at = now();
				this.#accept();
				this.#wake?.();
			},
		);
		this.#feed.over = true;
		this.#wake?.();
	}

	/** Whether a frame it reported is still owed: the copy has yet to deliver it. */
	owes(): boolean {
		return this.#evidence.owed.length > 0;
	}

	/** Judge again now, as after the readers' budget moved. */
	wake(): void {
		this.#wake?.();
	}

	/** Close the standby's subscription; a pending {@link verdict} resolves undefined. Idempotent. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#feed.close();
		this.#wake?.();
	}
}
