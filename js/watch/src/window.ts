import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { type Effect, type Getter, Signal } from "@moq/signals";
import type { BroadcastReader } from "./broadcast.ts";
import type { Sync } from "./sync.ts";

/** Where playback is, for choosing among presentation windows. */
export type Playhead = {
	/** The position on the clock, or undefined while nothing places it. */
	now?: Duration;
	/** The furthest position this timeline reached, kept while the clock is released between turns. */
	played?: Duration;
	/** Where the turn an audio reset cut off stood, until the clock is placed again. Only audio follows it. */
	interrupted?: Duration;
};

/** The playhead before any clock. */
export const UNPLACED: Playhead = {};

type Windowed = Pick<Catalog.AudioConfig, "broadcast" | "track" | "start" | "end" | "timescale">;

// What a probe needs of the broadcast it reads.
type Media = Pick<BroadcastReader, "relativeBroadcast"> & { out: Pick<BroadcastReader["out"], "active"> };

// The most openings asked about at once, newest first. A publisher schedules a splice or two ahead.
const MAX_PROBES = 8;

// A clock wait resolves up to its timer's 1 ms resolution early.
const EARLY = Duration.millis(1);

const opening = (config: Windowed) => Catalog.micros(config.start, config.timescale) ?? 0;
const ending = (config: Windowed) => Catalog.micros(config.end, config.timescale) ?? Number.POSITIVE_INFINITY;

/** Whether any rendition declares a presentation window. */
export function windowed(renditions: Record<string, Windowed>): boolean {
	return Object.values(renditions).some((config) => config.start !== undefined || config.end !== undefined);
}

// The renditions that may still play. One that ended before the furthest position already did.
function remaining<T extends Windowed>(renditions: Record<string, T>, { now, played }: Playhead): [string, T][] {
	const past = Math.max(now?.asMicros() ?? 0, played?.asMicros() ?? 0);
	return Object.entries(renditions).filter(([, config]) => ending(config) > past);
}

/**
 * The renditions to choose from: those whose window covers the playhead, or the next to open when
 * none does. Without a position, those covering the newest opening among `begun`, the ones known to
 * carry media, or the newest opening of all until any is.
 */
export function select<T extends Windowed>(
	renditions: Record<string, T>,
	playhead: Playhead,
	begun: ReadonlySet<number>,
): Record<string, T> {
	if (!windowed(renditions)) return renditions;
	const entries = remaining(renditions, playhead);
	const openings = entries.map(([, config]) => opening(config));
	let at: number;
	if (playhead.now) {
		const now = playhead.now.asMicros();
		at = openings.some((start) => start <= now) ? now : Math.min(...openings);
	} else {
		const known = openings.filter((start) => begun.has(start));
		at = Math.max(...(known.length > 0 ? known : openings));
	}
	const covering = entries.filter(([, config]) => opening(config) <= at && at < ending(config));
	// The live edge may lie past a declared end, but never past an open one.
	const open = playhead.now ? [] : covering.filter(([, config]) => config.end === undefined);
	return Object.fromEntries(open.length > 0 ? open : covering);
}

/** The rendition last selected, and the timeline it was selected on. */
export type Selected = { id: string; timeline: readonly unknown[] };

/**
 * {@link select}, but the rendition that `last` played on this `timeline` stays once every window closed
 * behind the playhead: its decoder already stopped at its end, and still holds its last picture and
 * paces what else plays out. A seek past every window selects nothing.
 */
export function keep<T extends Windowed>(
	renditions: Record<string, T>,
	playhead: Playhead,
	begun: ReadonlySet<number>,
	last: Selected | undefined,
	timeline: readonly unknown[],
): Record<string, T> {
	const showing = select(renditions, playhead, begun);
	if (!last || !Object.hasOwn(renditions, last.id) || Object.keys(showing).length > 0) return showing;
	if (last.timeline.some((value, index) => value !== timeline[index])) return showing;
	return { [last.id]: renditions[last.id] };
}

/** Learns which openings carry media still being written, so a join lands on the live turn rather than a scheduled one. */
export class Openings {
	readonly #begun = new Signal<ReadonlySet<number>>(new Set());
	/** The openings known to carry media, in microseconds. */
	readonly begun: Getter<ReadonlySet<number>> = this.#begun;
	// The openings asked about since a reset whose tracks finished, leaving all their media behind.
	readonly #finished = new Signal<ReadonlySet<number>>(new Set());
	#broadcast?: Media;
	#active?: Moq.Broadcast.Consumer;

	/**
	 * Ask each opening's first rendition of `ranked` whether it has a group, while the playhead is
	 * unknown and more than one opening could be live. Asks for metadata alone, until the clock is placed.
	 */
	run(effect: Effect, broadcast: Media | undefined, ranked: [string, Windowed][], playhead: Playhead): void {
		const active = broadcast?.out.active && effect.get(broadcast.out.active);
		if (broadcast !== this.#broadcast || active !== this.#active) {
			this.#broadcast = broadcast;
			this.#active = active;
			this.#begun.set(new Set());
			this.#finished.set(new Set());
		}
		// Only the join after a reset asks for these, so they do not outlast it.
		if (!playhead.interrupted && this.#finished.peek().size > 0) this.#finished.set(new Set());
		if (!broadcast || playhead.now) return;

		const picks = new Map<number, [string, Windowed]>();
		const kept = new Set(remaining(Object.fromEntries(ranked), playhead).map(([id]) => id));
		for (const [id, config] of ranked) {
			const start = opening(config);
			if (kept.has(id) && !picks.has(start)) picks.set(start, [id, config]);
		}
		if (picks.size < 2) return;

		for (const [start, [id, config]] of [...picks].sort(([a], [b]) => b - a).slice(0, MAX_PROBES)) {
			// Older openings cannot change the answer, except which comes first after a reset.
			if (!playhead.interrupted && this.#begun.peek().has(start)) break;
			effect.run((inner) => {
				const media = broadcast.relativeBroadcast(inner, config.broadcast);
				if (!media) return;
				const track = media.meta(Catalog.track(config, id)).subscribe();
				const finished = track.finished();
				const probe = track.ordered();
				inner.cleanup(() => probe.close());
				let carries = false;
				let ended = false;
				const settle = () => {
					if (inner.abort.aborted) return;
					if (carries && ended) this.#finished.update((finished) => new Set(finished).add(start));
					const live = carries && !ended;
					if (live === this.#begun.peek().has(start)) return;
					this.#begun.update((begun) => {
						const next = new Set(begun);
						if (live) next.add(start);
						else next.delete(start);
						return next;
					});
				};
				inner.spawn(async () => {
					// A track that failed or ended empty has nothing to join.
					if (!(await probe.largest().catch(() => undefined))) return;
					carries = true;
					settle();
				});
				// A finished track only left its media behind.
				inner.spawn(async () => {
					if (!(await finished.catch(() => undefined))) return;
					ended = true;
					settle();
				});
			});
		}
	}

	/**
	 * The openings of `renditions` to join at `playhead`: {@link begun}, or after a reset the first turn to
	 * open past the one it cut off, finished or not, since none of it was heard.
	 */
	following(effect: Effect, renditions: Record<string, Windowed>, { interrupted }: Playhead): ReadonlySet<number> {
		const begun = effect.get(this.#begun);
		if (!interrupted) return begun;
		const finished = effect.get(this.#finished);
		const openings = Object.values(renditions).map(opening);
		const next = Math.min(
			...openings.filter((at) => at > interrupted.asMicros() && (begun.has(at) || finished.has(at))),
		);
		return Number.isFinite(next) ? new Set([next]) : begun;
	}
}

/** Follows the clock across the windows of whatever is playing. */
export class Tracker {
	readonly #playhead = new Signal<Playhead>({});
	/** Where playback is, refreshed when the clock is placed or released and as it crosses a window's bound. */
	readonly playhead: Getter<Playhead> = this.#playhead;
	#timeline?: unknown[];
	#reached = Duration.ZERO;

	/** Follow `sync` over `renditions`. A new `identity` is another broadcast, whose timeline starts over. */
	run(effect: Effect, sync: Sync, identity: unknown, renditions: Record<string, Windowed>[]): void {
		const dvr = effect.get(sync.mode) === "dvr";
		const origin = effect.get(sync.origin);
		// Offline is not another broadcast yet: the same one may return where it left off.
		const timeline = [identity ?? this.#timeline?.[0], dvr, dvr ? origin.id : undefined];
		if (timeline.some((value, index) => value !== this.#timeline?.[index])) {
			this.#timeline = timeline;
			this.#reached = Duration.ZERO;
			this.#playhead.set({});
		}
		if (!renditions.some(windowed)) {
			this.#release();
			return;
		}

		effect.get(sync.out.timestamp);
		effect.get(sync.out.reference);
		effect.get(sync.playing);
		const boundaries = renditions
			.flatMap((section) => Object.values(section))
			.flatMap((config) => [opening(config), ending(config)])
			.filter(Number.isFinite)
			.sort((a, b) => a - b);
		const after = (at: Duration) => {
			const micros = at.asMicros();
			return boundaries.find((boundary) => boundary > micros);
		};
		// Never moves back over a window it already left, as a rising delay would.
		const reach = (now: Duration) => {
			this.#reached = this.#reached.max(now);
			const next = after(this.#reached);
			const { now: previous } = this.#playhead.peek();
			if (!previous || after(previous) !== next) {
				this.#playhead.set({ now: this.#reached, played: this.#reached });
			}
			return next;
		};

		const now = sync.now() ?? (dvr ? origin.start : undefined);
		if (!now) {
			this.#release();
			return;
		}
		let next = reach(now);
		// Instant playback has no advancing clock to cross a boundary: arrivals alone move it.
		if (effect.get(sync.out.instant)) return;
		effect.spawn(async () => {
			while (next !== undefined) {
				const boundary = Duration.micros(next);
				if (!(await sync.waitForWindow(boundary, effect.abort)) || effect.abort.aborted) return;
				// A switch to instant playback resolves the wait early, and reruns this.
				if (!sync.now()?.add(EARLY).ge(boundary)) return;
				next = reach(boundary);
			}
		});
	}

	/**
	 * A reset released the clock and dropped the audio received, `cut` being the latest rendition that
	 * sent any.
	 */
	interrupt(cut: Windowed | undefined): void {
		const { played, interrupted = played } = this.#playhead.peek();
		const at = cut ? this.#reached.max(Duration.micros(opening(cut))) : interrupted;
		this.#playhead.set({ ...(played && { played }), ...(at && { interrupted: at }) });
	}

	#release(): void {
		if (this.#playhead.peek().now) this.#playhead.set({ played: this.#reached });
	}
}
