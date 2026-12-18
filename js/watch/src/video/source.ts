import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { Broadcast } from "../broadcast.ts";
import type { Key } from "../feedback.ts";
import { SupportProbe } from "../support-probe.ts";
import type { Origin } from "../sync.ts";
import { decoderConfigKey, type PlaybackIdentity, playbackIdentity } from "./config.ts";
import { choose, enabledRenditions, MARGIN, price, steers } from "./selection.ts";
import { accepted } from "./supported.ts";

// The rate each rendition's media was measured to need, by name, on the broadcast path it was read
// from: a name means the same media only within one path.
type Observed = { path: Moq.Path.Valid; rates: ReadonlyMap<string, number> };

// No rendition observed.
const NONE: ReadonlyMap<string, number> = new Map();

// The rates `observed` on `path`.
function observedOn(path: Moq.Path.Valid | undefined, observed: Observed | undefined): ReadonlyMap<string, number> {
	return observed !== undefined && observed.path === path ? observed.rates : NONE;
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
	 * Maximum desired bitrate in bits per second, a cap rather than a hint: selection picks the
	 * best rendition within it, and `0` picks the lowest-priced rendition. A rendition's price is its
	 * declared bitrate, else the larger of what its coded size typically costs
	 * (`Catalog.Video.expectedBitrate`) and the rate its media was measured to need while it played.
	 * `name` overrides it. Omit it to select from the `rate` input instead.
	 */
	bitrate?: number;
};

/** Signals the source reads. */
export type SourceInput = {
	/** The broadcast to read video from. */
	broadcast: Getter<Broadcast | undefined>;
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
	readonly #snapshot = new Signal<number | undefined>(undefined);
	/** The sequence of the catalog snapshot the selection came from, set with it. @internal */
	readonly snapshot: Getter<number | undefined> = this.#snapshot;

	// The last defined `rate`, held while it is unknown, such as across a reconnect.
	#rate: number | undefined;

	// What the decoder measured of each rendition it read.
	readonly #observed = new Signal<Observed | undefined>(undefined);

	#signals = new Effect();

	constructor(props?: SourceProps) {
		this.in = {
			broadcast: getter(props?.broadcast),
			target: getter(props?.target),
			rate: getter(props?.rate),
		};

		this.#signals.run(this.#runCatalog.bind(this));
		this.#signals.run(this.#runSupported.bind(this));
		this.#signals.run(this.#runSelected.bind(this));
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
		const section = broadcast && effect.get(broadcast.out.catalog)?.video;
		const renditions = section?.renditions ?? {};
		// Snapshot the initial ranking. Rate and target changes steer selection without restarting probes.
		const target = this.in.target.peek();
		const rate = this.in.rate.peek() ?? this.#rate;
		const observed = observedOn(broadcast?.in.name.peek(), this.#observed.peek());
		const order = Catalog.Video.ranked(renditions).map(([name]) => name);
		const tag = broadcast ? { origin: effect.get(broadcast.origin), snapshot: effect.get(broadcast.snapshot) } : {};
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
		const { origin, snapshot } = effect.get(this.#probe.tag);
		const target = effect.get(this.in.target);
		// Read the rate only when it steers selection, so a pinned choice doesn't rerun with it.
		if (steers(available, target)) this.#rate = effect.get(this.in.rate) ?? this.#rate;
		const selected = choose(effect.get(this.#out.catalog), available, target, this.#rate, this.#observing(effect));
		// Even an empty selection belongs to its catalog, so a seek to it can clear the picture.
		effect.set(this.#origin, origin);
		effect.set(this.#snapshot, snapshot);
		if (!selected) return;

		effect.set(this.#out.track, selected);
		const config = available[selected];
		effect.set(this.#out.config, config);
		effect.set(this.#playback, playbackIdentity({ ...config, codec: this.#probe.codec(selected) }));
	}

	#runCeiling(effect: Effect): void {
		const available = enabledRenditions(effect.get(this.#out.available));
		const target = effect.get(this.in.target);
		const observed = this.#observing(effect);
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
	 * Record the rate, in bits per second, the media of the rendition `key` names was measured to
	 * need, which selection never prices it below while it declares no bitrate.
	 *
	 * @internal Fed by the decoder reading the rendition.
	 */
	observe(key: Key, rate: number): void {
		// Another broadcast's, such as an outgoing one still read during a switch, is other media.
		if (key.path !== this.in.broadcast.peek()?.in.name.peek()) return;
		const observed = this.#observed.peek();
		const rates = new Map(observed?.path === key.path ? observed.rates : undefined);
		if (rates.get(key.id) === rate) return;
		rates.set(key.id, rate);
		// Only renditions still offered, so a catalog that keeps renaming its own can't grow it.
		const available = this.#out.available.peek();
		for (const id of rates.keys()) if (!Object.hasOwn(available, id)) rates.delete(id);
		this.#observed.set({ path: key.path, rates });
	}

	// The rates observed on the broadcast selection reads now.
	#observing(effect: Effect): ReadonlyMap<string, number> {
		const broadcast = effect.get(this.in.broadcast);
		return observedOn(broadcast && effect.get(broadcast.in.name), effect.get(this.#observed));
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}
