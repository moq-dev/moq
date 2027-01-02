import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { BroadcastReader } from "../broadcast.ts";
import { SupportProbe } from "../support-probe.ts";
import type { Origin } from "../sync.ts";
import { keep, Openings, type Playhead, type Selected, UNPLACED, windowed } from "../window.ts";
import { decoderConfigKey } from "./config.ts";
import { choose } from "./selection.ts";
import { accepted } from "./supported.ts";

/** What the viewer wants from the audio rendition. */
export type Target = {
	/** Prefer this rendition by name when it is enabled and supported. */
	name?: string;

	/** Prefer this exact BCP-47 language tag when the named rendition is unavailable or unset. */
	lang?: string;
};

/** Signals the source reads. */
export type SourceInput = {
	/** The broadcast to read audio from. */
	broadcast: Getter<BroadcastReader | undefined>;

	/** @internal Where playback is, for choosing among rendition presentation windows. */
	playhead: Getter<Playhead>;

	/** The desired audio rendition or language. */
	target: Getter<Target | undefined>;
};

/** Constructor options for {@link Source}. */
export type SourceProps = Inputs<SourceInput>;

/** Signals the source derives. */
export type SourceOutput = {
	/** The catalog's audio section, or undefined when it has none. */
	catalog: Getter<Catalog.Audio | undefined>;
	/** The renditions this browser can decode, keyed by ID. */
	available: Getter<Record<string, Catalog.AudioConfig>>;

	/**
	 * Why no rendition can be chosen, or undefined while healthy or still probing. A
	 * `NotSupportedError` means the browser can decode none of the catalog's renditions.
	 */
	error: Getter<Error | undefined>;

	/** The active rendition's ID. */
	track: Getter<string | undefined>;
	/** The active rendition's config. */
	config: Getter<Catalog.AudioConfig | undefined>;

	/**
	 * The jitter the selected rendition advertises: a floor on the decoder's playout target.
	 *
	 * @internal Feeds the decoder.
	 */
	jitter: Getter<Duration | undefined>;
};

/**
 * Source handles catalog extraction, support checking, and rendition selection
 * for audio playback. The Decoder consumes whichever rendition it picks.
 */
export class Source {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<SourceInput>;

	// Renditions the WebCodecs decoder, or its polyfill, cannot play are filtered out.
	#probe = new SupportProbe<Catalog.AudioConfig>("audio", { accepted, key: decoderConfigKey });

	readonly #out = {
		catalog: new Signal<Catalog.Audio | undefined>(undefined),
		available: this.#probe.available,
		error: this.#probe.error,
		track: new Signal<string | undefined>(undefined),
		config: new Signal<Catalog.AudioConfig | undefined>(undefined),
		jitter: new Signal<Duration | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<SourceOutput> = this.#out;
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
		};

		this.#signals.run(this.#runCatalog.bind(this));
		this.#signals.run(this.#runSupported.bind(this));
		this.#signals.run(this.#runSelected.bind(this));
		this.#signals.run(this.#runOpenings.bind(this));
	}

	#runCatalog(effect: Effect): void {
		const broadcast = effect.get(this.in.broadcast);
		if (!broadcast) return;

		const catalog = effect.get(broadcast.out.catalog)?.audio;
		if (!catalog) return;

		effect.set(this.#out.catalog, catalog);
	}

	#runSupported(effect: Effect): void {
		// Read the catalog from the broadcast itself, so the probe result is tagged with the right one.
		const broadcast = effect.get(this.in.broadcast);
		const renditions = (broadcast && effect.get(broadcast.out.catalog)?.audio?.renditions) ?? {};
		const target = this.in.target.peek();
		const languages = globalThis.navigator?.languages ?? [];
		const lang = target?.lang?.toLowerCase();
		const order = Object.keys(renditions);
		if (lang !== undefined) {
			const matches = (name: string) => Number(renditions[name].lang?.toLowerCase() === lang);
			order.sort((a, b) => matches(b) - matches(a));
		}
		const tag = broadcast
			? { broadcast, origin: effect.get(broadcast.origin), snapshot: effect.get(broadcast.snapshot) }
			: {};
		this.#probe.run(effect, renditions, (candidates) => choose(candidates, target, languages), order, tag);
	}

	#runSelected(effect: Effect): void {
		const target = effect.get(this.in.target);

		const available = effect.get(this.#out.available);
		const placed = windowed(available);
		const playhead = placed ? effect.get(this.in.playhead) : UNPLACED;
		const { broadcast, origin, snapshot } = effect.get(this.#probe.tag);
		const timeline = [broadcast, origin?.id];
		const begun = this.#openings.following(effect, available, playhead);
		const showing = keep(available, playhead, begun, this.#last, timeline);
		const track = choose(showing, target, globalThis.navigator?.languages ?? []);
		if (track === undefined) {
			// A support probe can briefly have no available rendition while it replaces its result.
			// Keep the running unwindowed selection through that transient state, but clear a genuine
			// playhead miss so a retained ended rendition cannot keep playing.
			if (placed) {
				effect.set(this.#out.track, undefined);
				effect.set(this.#out.config, undefined);
				effect.set(this.#out.jitter, undefined);
			}
			// Even an empty selection belongs to its catalog, so a seek to it moves on.
			effect.set(this.#from, broadcast);
			effect.set(this.#origin, origin);
			effect.set(this.#snapshot, snapshot);
			return;
		}

		this.#last = { id: track, timeline };
		const config = available[track];
		effect.set(this.#out.track, track);
		effect.set(this.#out.config, config);
		effect.set(this.#out.jitter, config.jitter !== undefined ? Duration.millis(config.jitter) : undefined);
		effect.set(this.#from, broadcast);
		effect.set(this.#origin, origin);
		effect.set(this.#snapshot, snapshot);
	}

	#runOpenings(effect: Effect): void {
		const available = effect.get(this.#out.available);
		const playhead = windowed(available) ? effect.get(this.in.playhead) : UNPLACED;
		this.#openings.run(
			effect,
			effect.get(this.in.broadcast),
			Catalog.Audio.ranked(available).filter(([, config]) => config.enabled !== false),
			playhead,
		);
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}
