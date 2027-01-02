import { Duration, Instant, now, sleepUntil } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { BroadcastReader } from "../broadcast.ts";
import type { Key } from "../feedback.ts";
import { SupportProbe } from "../support-probe.ts";
import type { Origin } from "../sync.ts";
import { keep, Openings, type Playhead, type Selected, UNPLACED, windowed } from "../window.ts";
import { decoderConfigKey, type PlaybackIdentity, playbackIdentity } from "./config.ts";
import { choose, eligible, enabledRenditions, MARGIN, pinned, price, steers } from "./selection.ts";
import { accepted } from "./supported.ts";

// The media a rendition reads: its track, in the broadcast its catalog entry names.
type Media = Pick<Catalog.VideoConfig, "broadcast" | "track">;

// A rate a rendition's media was measured to need, and that media: the rendition's ID may later
// name other media, so only measurements for the media it still reads count.
type Measured = { media: Media; rate: number };

// What was measured of each rendition, by ID, on the catalog broadcast instance whose catalog listed it.
type Observed = {
	path: Moq.Path.Valid;
	active: Moq.Broadcast.Consumer | undefined;
	rates: ReadonlyMap<string, Measured>;
};

// The renditions whose decoder failed for good, by ID, on the catalog broadcast instance that listed them.
// Each failure holds only for the decoder inputs and the media broadcast it happened on.
type Failed = {
	path: Moq.Path.Valid;
	active: Moq.Broadcast.Consumer | undefined;
	renditions: ReadonlyMap<string, { playback: string; media: unknown }>;
};

// No rendition observed.
const NONE: ReadonlyMap<string, number> = new Map();

const BACKOFF_INITIAL = Duration.secs(2);
const BACKOFF_MAX = Duration.secs(30);
const BACKOFF_STABLE = Duration.secs(6);
const BACKOFF_RESET = Duration.secs(12);

type UpgradeBackoffEntry = {
	failures: number;
	headroom?: Instant;
	promoted?: Instant;
	// A lower rendition is replacing this one because of a rapid down-switch.
	descending?: boolean;
};

/** Automatic bandwidth upgrades only. Explicit and downward changes bypass this state. */
class UpgradeBackoff {
	readonly #entries = new Map<string, UpgradeBackoffEntry>();

	#cooldown(failures: number): Duration {
		return Duration.millis(
			Math.min(BACKOFF_MAX.asMillis(), BACKOFF_INITIAL.asMillis() * 2 ** Math.max(0, failures - 1)),
		);
	}

	retain(ids: Iterable<string>): void {
		const kept = new Set(ids);
		for (const id of this.#entries.keys()) if (!kept.has(id)) this.#entries.delete(id);
	}

	clear(): void {
		this.#entries.clear();
	}

	forget(id: string): void {
		this.#entries.delete(id);
	}

	fail(id: string): void {
		const entry = this.#entries.get(id) ?? { failures: 0 };
		entry.failures++;
		entry.headroom = undefined;
		entry.promoted = undefined;
		entry.descending = false;
		this.#entries.set(id, entry);
	}

	promoted(id: string, at: Instant = now()): void {
		const entry = this.#entries.get(id) ?? { failures: 0 };
		entry.promoted = at;
		entry.headroom = undefined;
		entry.descending = false;
		this.#entries.set(id, entry);
	}

	#protected(entry: UpgradeBackoffEntry, at: Instant, opening: boolean): boolean {
		if (opening) return true;
		return entry.promoted !== undefined && (entry.descending || at.since(entry.promoted).lt(BACKOFF_STABLE));
	}

	#reset(id: string, entry: UpgradeBackoffEntry): void {
		entry.failures = 0;
		entry.headroom = undefined;
		if (entry.promoted === undefined) this.#entries.delete(id);
	}

	/** Forgets the failures of a rendition that stayed on screen. */
	stable(id: string, at: Instant = now()): void {
		const entry = this.#entries.get(id);
		if (entry?.promoted && !entry.descending && !at.since(entry.promoted).lt(BACKOFF_STABLE)) {
			this.#entries.delete(id);
		}
	}

	/** Bandwidth is replacing the playing rendition, charged by {@link leave} only once it does. */
	descend(id: string, at: Instant = now()): void {
		const entry = this.#entries.get(id);
		if (entry?.promoted && at.since(entry.promoted).lt(BACKOFF_STABLE)) entry.descending = true;
	}

	/** The playing rendition stays after all. */
	hold(id: string): void {
		const entry = this.#entries.get(id);
		if (entry) entry.descending = false;
	}

	/** Forgets the promotion, as a switch bandwidth did not cause says nothing about the rendition. */
	unmark(id: string): void {
		const entry = this.#entries.get(id);
		if (!entry) return;
		entry.promoted = undefined;
		entry.descending = false;
		if (entry.failures === 0) this.#entries.delete(id);
	}

	/** Another rendition replaced this one. */
	leave(id: string): void {
		if (this.#entries.get(id)?.descending) this.fail(id);
		else this.unmark(id);
	}

	observeHeadroom(id: string, headroom: boolean, at: Instant = now(), opening = false): void {
		const entry = this.#entries.get(id);
		if (!entry || entry.failures === 0) return;
		if (!headroom) {
			entry.headroom = undefined;
			return;
		}
		if (entry.promoted !== undefined && (entry.descending || at.since(entry.promoted).lt(BACKOFF_STABLE))) return;
		const since = entry.headroom ?? at;
		entry.headroom = since;
		if (
			!this.#protected(entry, at, opening) &&
			!at.since(since).lt(this.#cooldown(entry.failures).add(BACKOFF_RESET))
		) {
			this.#reset(id, entry);
		}
	}

	permits(id: string, rate: number, bitrate: number, at: Instant = now(), opening = false): boolean {
		const entry = this.#entries.get(id);
		if (!entry) return true;
		if (entry.failures === 0) return true;
		const headroom = bitrate <= Math.round(rate * MARGIN);
		if (!headroom) {
			entry.headroom = undefined;
			return false;
		}
		const since = entry.headroom ?? at;
		entry.headroom = since;
		const cooldown = this.#cooldown(entry.failures);
		if (!this.#protected(entry, at, opening) && !at.since(since).lt(cooldown.add(BACKOFF_RESET))) {
			this.#reset(id, entry);
			return true;
		}
		return !at.since(since).lt(cooldown);
	}

	deadline(at: Instant = now()): Instant | undefined {
		let earliest: Instant | undefined;
		for (const entry of this.#entries.values()) {
			if (entry.failures === 0) continue;
			for (const candidate of [
				entry.headroom?.saturatingAdd(this.#cooldown(entry.failures)),
				entry.headroom?.saturatingAdd(this.#cooldown(entry.failures).add(BACKOFF_RESET)),
			]) {
				if (candidate?.gt(at) && (earliest === undefined || candidate.lt(earliest))) earliest = candidate;
			}
		}
		return earliest;
	}
}

// Whether the rendition `available` lists as `id` still reads `media`: a track name keeps its
// content, so only a different track or broadcast makes a measurement stale.
function reads(available: Record<string, Catalog.VideoConfig>, id: string, media: Media): boolean {
	if (!Object.hasOwn(available, id)) return false;
	const config = available[id];
	return config.broadcast === media.broadcast && Catalog.track(config, id) === Catalog.track(media, id);
}

// The rates `observed` on `path` for `active` of the media the renditions `available` lists still read.
function observedOn(
	path: Moq.Path.Valid | undefined,
	active: Moq.Broadcast.Consumer | undefined,
	observed: Observed | undefined,
	available: Record<string, Catalog.VideoConfig>,
	read: (closed: Getter<unknown>) => unknown,
): ReadonlyMap<string, number> {
	if (observed === undefined || observed.path !== path || observed.active !== active) return NONE;
	if (active !== undefined && read(active.closed) !== undefined) return NONE;
	const rates = new Map<string, number>();
	for (const [id, { media, rate }] of observed.rates) {
		if (reads(available, id, media)) rates.set(id, rate);
	}
	return rates;
}

/** What the viewer wants from the video rendition; the source picks the best one within it. */
export type Target = {
	/** A rendition ID to select, overriding every other field while that rendition is enabled and this browser can decode it. */
	name?: string;

	/** Maximum desired pixel area (codedWidth * codedHeight). */
	pixels?: number;

	/**
	 * Maximum desired width in pixels as shown: the coded width, or the coded height once the
	 * section's rotation turns the picture sideways.
	 */
	width?: number;

	/**
	 * Maximum desired height in pixels as shown, like `width`. With `width`, the box's shape also prefers the
	 * renditions shown in its orientation, landscape or portrait.
	 */
	height?: number;

	/**
	 * Desired bitrate budget in bits per second: selection picks the best rendition priced within it,
	 * or the lowest-priced rendition when none fits (so `0` picks the lowest). A rendition's price is
	 * its declared bitrate, else the larger of what its coded size typically costs
	 * (`Catalog.Video.expectedBitrate`) and the rate its media was measured to need while it played.
	 * Not a guarantee: `name` overrides it, orientation and preference narrow the candidates first, and
	 * a size budget's ranking wins where they conflict. Omit it to select from the `rate` input instead.
	 */
	bitrate?: number;
};

/** Signals the source reads. */
export type SourceInput = {
	/** The broadcast to read video from. */
	broadcast: Getter<BroadcastReader | undefined>;

	/** @internal Where playback is, for choosing among rendition presentation windows. */
	playhead: Getter<Playhead>;
	/** The desired rendition, or automatic selection when unset. */
	target: Getter<Target | undefined>;

	/**
	 * The receive rate in bits per second this video may spend, used to auto-select a rendition
	 * when the target has no explicit bitrate. A `Player` wires its viewer grant less its audio.
	 * While `undefined`, selection keeps the last rate it had, or ranks alone without one.
	 */
	rate: Getter<number | undefined>;
};

/** Constructor options for {@link Source}. */
export type SourceProps = Inputs<SourceInput>;

/** Signals the source derives. */
export type SourceOutput = {
	/** The catalog's video section, or undefined when it has none. */
	catalog: Getter<Catalog.Video | undefined>;
	/** The renditions this browser can decode, keyed by ID. */
	available: Getter<Record<string, Catalog.VideoConfig>>;

	/**
	 * Why no rendition can be chosen, or undefined while healthy or still probing. A
	 * `NotSupportedError` means the browser can decode none of the catalog's renditions.
	 */
	error: Getter<Error | undefined>;

	/** The active rendition's ID. */
	track: Getter<string | undefined>;
	/** The active rendition's config. */
	config: Getter<Catalog.VideoConfig | undefined>;

	/**
	 * The receive rate, in bits per second, at which selection settles on the best rendition
	 * the target allows, priced as selection prices it (a declared bitrate, else the larger of what
	 * its coded size typically costs and the rate it was measured to need). Automatic selection
	 * also covers the rendition still playing. Undefined when neither has a price.
	 * A size-priced rendition may send less than its price, so the claim, and a
	 * relay's probe up to it, can overshoot. A player claims it as its viewer ceiling, so a grant that
	 * reaches it makes that rendition selectable.
	 *
	 * @internal Feeds the player's viewer claim.
	 */
	ceiling: Getter<number | undefined>;
};

/**
 * Source handles catalog extraction, support checking, and rendition selection
 * for video playback. The Decoder consumes whichever rendition it picks.
 */
export class Source {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<SourceInput>;

	// Renditions the WebCodecs decoder cannot play are filtered out.
	#probe = new SupportProbe<Catalog.VideoConfig>("video", { accepted, key: decoderConfigKey });

	readonly #out = {
		catalog: new Signal<Catalog.Video | undefined>(undefined),
		available: this.#probe.available,
		error: this.#probe.error,
		track: new Signal<string | undefined>(undefined),
		config: new Signal<Catalog.VideoConfig | undefined>(undefined),
		ceiling: new Signal<number | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<SourceOutput> = this.#out;
	readonly #playback = new Signal<PlaybackIdentity | undefined>(undefined);
	/** The selected decoder inputs with the codec spelling accepted by WebCodecs. @internal */
	readonly playback: Getter<PlaybackIdentity | undefined> = this.#playback;
	/** Whether startup still needs a playable rendition. @internal */
	readonly pending: Getter<boolean> = this.#probe.pending;
	readonly #origin = new Signal<Origin | undefined>(undefined);
	/** The timeline origin of the catalog snapshot the selection came from, set with it. @internal */
	readonly origin: Getter<Origin | undefined> = this.#origin;
	readonly #from = new Signal<BroadcastReader | undefined>(undefined);
	/** The broadcast whose catalog the selection came from, set with it. @internal */
	readonly from: Getter<BroadcastReader | undefined> = this.#from;
	readonly #snapshot = new Signal<number | undefined>(undefined);
	/** The sequence of the catalog snapshot the selection came from, set with it. @internal */
	readonly snapshot: Getter<number | undefined> = this.#snapshot;

	/** The smallest rendition whatever the target asks for, else the cheapest among unsized ones. @internal */
	readonly lightest: Getter<{ id: string; playback: PlaybackIdentity } | undefined>;

	// The last defined `rate`, held while it is unknown, such as across a reconnect.
	#rate: number | undefined;
	// The last broadcast seen by #runSupported, so switching broadcasts resets selection hysteresis.
	#broadcast: BroadcastReader | undefined;
	#broadcastPath: Moq.Path.Valid | undefined;
	#broadcastActive: Moq.Broadcast.Consumer | undefined;
	// The last selection, held up to the full rate until the decoder reports what plays.
	#track: string | undefined;
	readonly #backoff = new UpgradeBackoff();
	readonly #backoffWake = new Signal(0);
	#backoffTimer?: { deadline: Instant; abort: AbortController };
	// The automatic upgrade replacing #running, and whether the decoder began opening it.
	#upgrade?: { id: string; opening: boolean };
	// The rendition the decoder plays, which the selection leaves before its replacement is ready.
	readonly #running = new Signal<string | undefined>(undefined);
	#catalogIdentity?: Map<string, string>;
	#context?: {
		broadcast: BroadcastReader | undefined;
		origin: unknown;
		steering: boolean;
		rate: number | undefined;
	};

	// What the decoder measured of each rendition it read.
	readonly #observed = new Signal<Observed | undefined>(undefined);

	readonly #failures = new Signal<Failed | undefined>(undefined);
	// The renditions selection skipped when it last ran.
	#skipped: ReadonlySet<string> = new Set();
	// What selection may pick from: the enabled renditions, without the failed ones while another is left.
	readonly #candidates = new Signal<Record<string, Catalog.VideoConfig>>({});
	readonly #failed = new Signal(false);
	/** Whether automatic selection has only renditions that already failed to decode. @internal */
	readonly failed: Getter<boolean> = this.#failed;
	readonly #retries = new Signal(0);
	readonly #attempt = new Signal(0);
	/** Counts retries, set with the selection each one led to. @internal */
	readonly attempt: Getter<number> = this.#attempt;

	// What selection last chose, which it keeps past the last window's end.
	#last: Selected | undefined;

	// Which presentation windows carry media, for a join before the clock is placed.
	#openings = new Openings();

	#signals = new Effect();

	constructor(props?: SourceProps) {
		this.in = {
			broadcast: getter(props?.broadcast),
			playhead: getter(props?.playhead ?? UNPLACED),
			target: getter(props?.target),
			rate: getter(props?.rate),
		};

		this.lightest = this.#signals.computed((effect) => {
			const available = enabledRenditions(effect.get(this.#out.available));
			const id = choose(effect.get(this.#out.catalog), available, { pixels: 0, bitrate: 0 }, undefined, NONE);
			if (id === undefined) return undefined;
			return { id, playback: playbackIdentity({ ...available[id], codec: this.#probe.codec(id) }) };
		});
		this.#signals.run(this.#runCatalog.bind(this));
		this.#signals.run(this.#runSupported.bind(this));
		this.#signals.run(this.#runSelected.bind(this));
		this.#signals.run(this.#runOpenings.bind(this));
		this.#signals.run(this.#runCeiling.bind(this));
	}

	#armBackoffTimer(): void {
		const deadline = this.#backoff.deadline();
		if (this.#backoffTimer?.deadline.eq(deadline ?? Instant.ZERO)) return;
		this.#backoffTimer?.abort.abort();
		this.#backoffTimer = undefined;
		if (deadline === undefined) return;
		const abort = new AbortController();
		this.#backoffTimer = { deadline, abort };
		void sleepUntil(deadline, { signal: abort.signal, ref: false }).then(
			() => {
				if (this.#backoffTimer?.deadline !== deadline) return;
				this.#backoffTimer = undefined;
				this.#backoffWake.update((wake) => wake + 1);
			},
			() => {},
		);
	}

	#runCatalog(effect: Effect): void {
		const broadcast = effect.get(this.in.broadcast);
		if (!broadcast) return;

		const catalog = effect.get(broadcast.out.catalog)?.video;
		if (!catalog) return;

		effect.set(this.#out.catalog, catalog);
	}

	#runSupported(effect: Effect): void {
		// Read the catalog from the broadcast itself, so the probe result is tagged with the right one.
		const broadcast = effect.get(this.in.broadcast);
		const path = broadcast ? effect.get(broadcast.path) : undefined;
		const active = broadcast?.out.active ? effect.get(broadcast.out.active) : undefined;
		if (broadcast !== this.#broadcast || path !== this.#broadcastPath || active !== this.#broadcastActive) {
			this.#broadcast = broadcast;
			this.#broadcastPath = path;
			this.#broadcastActive = active;
			this.#track = undefined;
			this.#upgrade = undefined;
			this.#running.set(undefined);
			this.#catalogIdentity = undefined;
			this.#backoff.clear();
			this.#backoffTimer?.abort.abort();
			this.#backoffTimer = undefined;
		}
		const section = broadcast && effect.get(broadcast.out.catalog)?.video;
		const renditions = section?.renditions ?? {};
		// Snapshot the initial ranking. Rate and target changes steer selection without restarting probes.
		const target = this.in.target.peek();
		const rate = this.in.rate.peek() ?? this.#rate;
		const observed = observedOn(
			broadcast?.path.peek(),
			broadcast?.out.active?.peek(),
			this.#observed.peek(),
			renditions,
			(closed) => closed.peek(),
		);
		const order = Catalog.Video.ranked(renditions).map(([name]) => name);
		const tag = broadcast
			? { broadcast, origin: effect.get(broadcast.origin), snapshot: effect.get(broadcast.snapshot) }
			: {};
		this.#probe.run(
			effect,
			renditions,
			(candidates) => choose(section, candidates, target, rate, observed),
			order,
			tag,
		);
	}

	#runSelected(effect: Effect): void {
		effect.get(this.#backoffWake);
		const available = enabledRenditions(effect.get(this.#out.available));
		const placed = windowed(available);
		const playhead = placed ? effect.get(this.in.playhead) : UNPLACED;
		const { broadcast, origin, snapshot } = effect.get(this.#probe.tag);
		const target = effect.get(this.in.target);
		const timeline = [broadcast, origin?.id];
		const showing = keep(available, playhead, effect.get(this.#openings.begun), this.#last, timeline);
		// A pinned rendition is the viewer's choice, so it stays selected even after it failed.
		const skipped = pinned(showing, target) ? new Set<string>() : this.#skip(effect, showing);
		const working = Object.fromEntries(Object.entries(showing).filter(([id]) => !skipped.has(id)));
		const failed = skipped.size > 0 && Object.keys(working).length === 0;
		const candidates = failed ? showing : working;
		this.#skipped = skipped;
		this.#candidates.set(candidates);
		this.#failed.set(failed);
		this.#attempt.set(effect.get(this.#retries));
		// Read the rate only when it steers selection, so a pinned choice doesn't rerun with it.
		const steering = steers(available, target);
		if (steering) this.#rate = effect.get(this.in.rate) ?? this.#rate;
		const rate = this.#rate;
		const context = this.#context;
		const sameStream = context !== undefined && context.broadcast === broadcast && context.origin === origin;
		const observed = this.#observing(effect, available);
		const catalogIdentity = new Map(
			Object.entries(showing).map(([id, config]) => [
				id,
				JSON.stringify([config.broadcast, Catalog.track(config, id)]),
			]),
		);
		if (this.#catalogIdentity) {
			for (const [id, identity] of this.#catalogIdentity) {
				if (catalogIdentity.get(id) !== identity) {
					this.#backoff.forget(id);
					if (this.#upgrade?.id === id) this.#upgrade = undefined;
				}
			}
		}
		this.#catalogIdentity = catalogIdentity;
		const catalog = effect.get(this.#out.catalog);
		const eligibleSet = eligible(catalog, candidates, target);
		const running = this.#running.peek();
		const old = this.#track;
		const oldAllowed = old !== undefined && Object.hasOwn(eligibleSet, old);
		const runningAllowed = running !== undefined && Object.hasOwn(eligibleSet, running);
		// Explicit pins (`target.name`/`target.bitrate`) and orientation/cap-forced switches off the
		// playing rendition reset the ABR context, matching Rust's `turned_away`. Ordinary viewport
		// resizes and failed intermediate candidates do not.
		const sameContext = sameStream && steering && (running === undefined || runningAllowed);
		// Keep the full-rate allowance on an opening through estimate noise, including during a
		// forced viewport turn whose replacement is still opening (`runningAllowed === false`).
		const hold = sameStream && steering && context.steering && oldAllowed ? old : (running ?? old);
		// With nothing left to try, stay on the rendition whose failure shows.
		const held = failed && old !== undefined && Object.hasOwn(showing, old);
		const chosen = held ? old : choose(catalog, candidates, target, rate, observed, hold);
		let selected = chosen;
		const at = now();
		const priced = (id: string | undefined) =>
			id !== undefined && Object.hasOwn(showing, id) ? price(showing[id], observed.get(id)) : undefined;
		this.#backoff.retain(Object.keys(showing));
		for (const id of Object.keys(showing)) {
			const bitrate = priced(id);
			this.#backoff.observeHeadroom(
				id,
				steering && rate !== undefined && bitrate !== undefined && bitrate <= Math.round(rate * MARGIN),
				at,
				this.#upgrade?.id === id,
			);
		}
		// Upgrades and down-switches are judged against the rendition on screen, which the selection
		// leaves as soon as its replacement starts opening. With nothing playing there is neither.
		const runningPrice = priced(running);
		if (running !== undefined) this.#backoff.stable(running, at);
		if (!sameContext) {
			// Explicit pins, orientation/cap-forced switches, and broadcast/origin changes are
			// intentional switches and never count as ABR failures.
			this.#upgrade = undefined;
			if (running !== undefined) this.#backoff.unmark(running);
		} else if (chosen !== old) {
			const oldPrice = priced(old);
			const chosenPrice = priced(chosen);
			if (
				running !== undefined &&
				runningPrice !== undefined &&
				chosen !== undefined &&
				chosenPrice !== undefined &&
				rate !== undefined
			) {
				const dropped = context.steering && context.rate !== undefined && rate < context.rate;
				const upgrade = this.#upgrade;
				let current = oldAllowed ? old : running;
				if (
					context.steering &&
					oldAllowed &&
					oldPrice !== undefined &&
					upgrade?.id === old &&
					dropped &&
					chosenPrice < oldPrice
				) {
					if (upgrade.opening) this.#backoff.fail(old);
					current = running;
				}
				this.#upgrade = undefined;
				if (
					chosenPrice > runningPrice &&
					!this.#backoff.permits(chosen, rate, chosenPrice, at, upgrade?.id === chosen)
				) {
					const permitted = Object.fromEntries(
						Object.entries(candidates).filter(([id]) => {
							const bitrate = priced(id);
							return (
								id === current ||
								bitrate === undefined ||
								bitrate <= runningPrice ||
								this.#backoff.permits(id, rate, bitrate, at, upgrade?.id === id)
							);
						}),
					);
					selected = choose(catalog, permitted, target, rate, observed, current);
				}
				const selectedPrice = priced(selected);
				if (selected !== undefined && selectedPrice !== undefined && selectedPrice > runningPrice) {
					this.#upgrade = upgrade?.id === selected ? upgrade : { id: selected, opening: false };
				}
				if (selectedPrice === undefined || selectedPrice >= runningPrice) this.#backoff.hold(running);
				else if (dropped) this.#backoff.descend(running, at);
				else if (context.steering && rate === context.rate) this.#backoff.unmark(running);
			} else {
				this.#upgrade = undefined;
				if (running !== undefined) this.#backoff.unmark(running);
			}
		}
		this.#track = selected;
		this.#context = { broadcast, origin, steering, rate };
		this.#armBackoffTimer();
		// Even an empty selection belongs to its catalog, so a seek to it can clear the picture.
		effect.set(this.#from, broadcast);
		effect.set(this.#origin, origin);
		effect.set(this.#snapshot, snapshot);
		if (!selected) {
			// A support probe can briefly have no available rendition while it replaces its result.
			// Keep the running unwindowed selection through that transient state, but clear a genuine
			// playhead miss so a retained ended rendition cannot keep playing.
			if (placed) {
				effect.set(this.#out.track, undefined);
				effect.set(this.#out.config, undefined);
				effect.set(this.#playback, undefined);
			}
			return;
		}

		this.#last = { id: selected, timeline };
		effect.set(this.#out.track, selected);
		const config = showing[selected];
		effect.set(this.#out.config, config);
		effect.set(this.#playback, playbackIdentity({ ...config, codec: this.#probe.codec(selected) }));
	}

	#runOpenings(effect: Effect): void {
		const available = enabledRenditions(effect.get(this.#out.available));
		const playhead = windowed(available) ? effect.get(this.in.playhead) : UNPLACED;
		this.#openings.run(effect, effect.get(this.in.broadcast), Catalog.Video.ranked(available), playhead);
	}

	#runCeiling(effect: Effect): void {
		const available = effect.get(this.#candidates);
		const target = effect.get(this.in.target);
		const observed = this.#observing(effect, available);
		// An unlimited rate picks the best rendition bandwidth could ever buy.
		const best = choose(effect.get(this.#out.catalog), available, target, Number.POSITIVE_INFINITY, observed);
		// Priced as selection prices it, so the ceiling reaches a source that declares no bitrate.
		const bitrate = best === undefined ? undefined : price(available[best], observed.get(best));
		// Only replacements need the margin. A cheaper selection must still fund the
		// rendition playing until the decoder actually hands over to it.
		let ceiling = bitrate;
		if (steers(available, target)) {
			const running = effect.get(this.#running);
			const current =
				running !== undefined && Object.hasOwn(available, running)
					? price(available[running], observed.get(running))
					: undefined;
			ceiling = bitrate === undefined ? current : Math.max(Math.ceil(bitrate / MARGIN), current ?? 0);
		}
		effect.set(this.#out.ceiling, ceiling, undefined);
	}

	/**
	 * Record the rate, in bits per second, `media` was measured to need in its latest window when
	 * read as the rendition `key` names, which selection never prices that rendition below while it
	 * declares no bitrate, still reads that media, and the catalog broadcast (`active`) stays live.
	 *
	 * @internal Fed by the decoder reading the rendition.
	 */
	observe(key: Key, media: Media, rate: number, active?: Moq.Broadcast.Consumer): void {
		// Another broadcast's, such as an outgoing one still read during a switch, is other media.
		const broadcast = this.in.broadcast.peek();
		if (!broadcast || key.path !== broadcast.path.peek()) return;
		const current = broadcast.out.active?.peek();
		if (active !== current) return;
		if (current !== undefined && current.closed.peek() !== undefined) return;
		const observed = this.#observed.peek();
		const same = observed?.path === key.path && observed.active === current;
		const rates = new Map(same ? observed.rates : undefined);
		const last = rates.get(key.id);
		if (last?.rate === rate && last.media.broadcast === media.broadcast && last.media.track === media.track) {
			return;
		}
		rates.set(key.id, { media, rate });
		// Only media still offered, so a catalog that keeps renaming its own can't grow it.
		const available = this.#out.available.peek();
		for (const [id, measured] of rates) {
			if (!reads(available, id, measured.media)) rates.delete(id);
		}
		this.#observed.set({ path: key.path, active: current, rates });
	}

	// The rates observed on the broadcast selection reads now, of the media `available` still reads.
	#observing(effect: Effect, available: Record<string, Catalog.VideoConfig>): ReadonlyMap<string, number> {
		const broadcast = effect.get(this.in.broadcast);
		const path = broadcast && effect.get(broadcast.path);
		const active = broadcast?.out.active && effect.get(broadcast.out.active);
		return observedOn(path, active, effect.get(this.#observed), available, (closed) => effect.get(closed));
	}

	/**
	 * Record that the rendition `key` names failed to decode for good, playing `playback` read from the
	 * broadcast `media` under the catalog broadcast `active`. Returns whether automatic selection moves
	 * on to another rendition. It skips this one until its media, decoder inputs, or catalog broadcast
	 * change, or a {@link retry}.
	 *
	 * @internal Fed by the decoder reading the rendition.
	 */
	fail(key: Key, playback: PlaybackIdentity, media: unknown, active?: Moq.Broadcast.Consumer): boolean {
		const broadcast = this.in.broadcast.peek();
		if (!broadcast || key.path !== broadcast.path.peek() || active !== broadcast.out.active?.peek()) return false;
		const available = enabledRenditions(this.#out.available.peek());
		const previous = this.#failures.peek();
		const same = previous?.path === key.path && previous.active === active;
		// Only renditions still offered, so a catalog that keeps renaming its own can't grow it.
		const kept = same ? [...previous.renditions].filter(([id]) => Object.hasOwn(available, id)) : [];
		const renditions = new Map(kept).set(key.id, { playback: JSON.stringify(playback), media });
		this.#failures.set({ path: key.path, active, renditions });
		if (pinned(available, this.in.target.peek())) return false;
		return Object.keys(available).some((id) => id !== key.id && !this.#skipped.has(id));
	}

	/**
	 * The pixel cap under which selection moves off the rendition `id` to a smaller one, given the
	 * caller's `target`, or undefined when nothing it may select is smaller.
	 *
	 * @internal
	 */
	under(effect: Effect, id: string, target: Target | undefined): number | undefined {
		const available = enabledRenditions(effect.get(this.#out.available));
		if (!Object.hasOwn(available, id) || pinned(available, target)) return undefined;
		const area = (config: Catalog.VideoConfig) => (config.codedWidth ?? 0) * (config.codedHeight ?? 0);
		const size = area(available[id]);
		const pixels = Math.min(target?.pixels ?? size, size - 1);
		if (pixels <= 0) return undefined;
		const candidates = effect.get(this.#candidates);
		const next = choose(effect.get(this.#out.catalog), candidates, { ...target, pixels }, undefined, NONE);
		return next !== undefined && area(candidates[next]) > 0 && area(candidates[next]) < size ? pixels : undefined;
	}

	/** Forget which renditions failed, so selection may pick them again. @internal */
	forget(): void {
		this.#failures.set(undefined);
		this.#backoff.clear();
		this.#upgrade = undefined;
		this.#backoffTimer?.abort.abort();
		this.#backoffTimer = undefined;
	}

	/** {@link forget} the failures and start the selection over, even when it stays the same. @internal */
	retry(): void {
		this.forget();
		this.#retries.update((retries) => retries + 1);
	}

	/** Decoder notification that a rendition started opening. @internal */
	opening(id: string): void {
		if (this.#upgrade?.id === id) this.#upgrade.opening = true;
	}

	/** Decoder notification that a rendition replaced the one playing. @internal */
	promoted(id: string): void {
		const running = this.#running.peek();
		if (running !== id) {
			if (running !== undefined) this.#backoff.leave(running);
			this.#backoff.unmark(id);
			this.#running.set(id);
		}
		if (this.#upgrade?.id !== id) return;
		this.#upgrade = undefined;
		this.#backoff.promoted(id);
	}

	/** Decoder notification that nothing plays. @internal */
	stopped(): void {
		const running = this.#running.peek();
		if (running !== undefined) this.#backoff.unmark(running);
		this.#running.set(undefined);
	}

	// The renditions `available` lists that failed as they are now.
	#skip(effect: Effect, available: Record<string, Catalog.VideoConfig>): Set<string> {
		const skipped = new Set<string>();
		const broadcast = effect.get(this.in.broadcast);
		const failures = effect.get(this.#failures);
		if (!broadcast || !failures || failures.path !== effect.get(broadcast.path)) return skipped;
		if (failures.active !== (broadcast.out.active && effect.get(broadcast.out.active))) return skipped;
		for (const [id, { playback, media }] of failures.renditions) {
			if (!Object.hasOwn(available, id)) continue;
			const config = available[id];
			if (JSON.stringify(playbackIdentity({ ...config, codec: this.#probe.codec(id) })) !== playback) continue;
			// Another broadcast's media can restart on its own. While it is offline, nothing changed.
			const source = config.broadcast && broadcast.relativeBroadcast(effect, config.broadcast);
			if (source && source.closed !== media) continue;
			skipped.add(id);
		}
		return skipped;
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#backoffTimer?.abort.abort();
		this.#backoffTimer = undefined;
		this.#backoff.clear();
		this.#running.set(undefined);
		this.#catalogIdentity = undefined;
		this.#signals.close();
	}
}
