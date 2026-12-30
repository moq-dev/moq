import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { BroadcastReader } from "../broadcast.ts";
import type { Key } from "../feedback.ts";
import { SupportProbe } from "../support-probe.ts";
import type { Origin } from "../sync.ts";
import { keep, Openings, type Playhead, type Selected, UNPLACED, windowed } from "../window.ts";
import { decoderConfigKey, type PlaybackIdentity, playbackIdentity } from "./config.ts";
import { choose, enabledRenditions, MARGIN, pinned, price, steers } from "./selection.ts";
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
	 * its coded size typically costs and the rate it was measured to need), or undefined when that
	 * rendition is unpriced. A size-priced rendition may send less than its price, so the claim, and a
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
	// The last selected rendition, held up to the full rate before rate-steered selection switches down.
	#track: string | undefined;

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
		if (broadcast !== this.#broadcast) {
			this.#broadcast = broadcast;
			this.#track = undefined;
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
		if (steers(available, target)) this.#rate = effect.get(this.in.rate) ?? this.#rate;
		const observed = this.#observing(effect, available);
		// With nothing left to try, stay on the rendition whose failure shows.
		const held = failed && this.#track !== undefined && Object.hasOwn(showing, this.#track);
		const selected = held
			? this.#track
			: choose(effect.get(this.#out.catalog), candidates, target, this.#rate, observed, this.#track);
		this.#track = selected;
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
		if (bitrate === undefined) return;
		// Only the rate's discounted share counts, so it must reach the bitrate over the margin.
		const ceiling = steers(available, target) ? Math.ceil(bitrate / MARGIN) : bitrate;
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
	}

	/** {@link forget} the failures and start the selection over, even when it stays the same. @internal */
	retry(): void {
		this.forget();
		this.#retries.update((retries) => retries + 1);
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
		this.#signals.close();
	}
}
