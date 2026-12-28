import { follow } from "@moq/browser";
import type { Duration } from "@moq/clock";
import type { Stats } from "@moq/hang";
import type * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Derived, type Getter, Signal } from "@moq/signals";
import type { Slot } from "./publication.ts";
import type { Capture } from "./video/capture.ts";

/** The media kind of a rendition, selecting its catalog section (`video`, `audio`, or `text`). */
export type Kind = "video" | "audio" | "text";

/**
 * A registered rendition, read-only: its catalog ID, kind, and what its producer wrote. Narrow on
 * `kind` to read the config of its catalog section.
 */
export type RenditionInfo = {
	[K in Kind]: {
		/** The stable catalog ID and initial track name, e.g. `"video/hd"`. */
		readonly name: string;
		/** Which catalog section this rendition lands in. */
		readonly kind: K;
		/** The catalog entry its producer wrote, or `undefined` while it is left out of the catalog. */
		readonly config: Getter<
			| {
					/** A video rendition's catalog entry. */
					video: Catalog.VideoConfig;
					/** An audio rendition's catalog entry. */
					audio: Catalog.AudioConfig;
					/** A text rendition's catalog entry. */
					text: Catalog.TextConfig;
			  }[K]
			| undefined
		>;
		/** What its producer has sent, as the stats track reports it, or `undefined` while unreported. */
		readonly stats: Getter<Stats.RenditionInput | undefined>;
		/** Why it stopped publishing, or `undefined` while nothing failed. */
		readonly error: Getter<Error | undefined>;
	};
}[Kind];

/** @internal Register a handle whose track and teardown belong to its broadcast. */
export let makeRendition: <Config>(
	name: string,
	kind: Kind,
	track: Getter<Moq.Track.Producer | undefined>,
	slot: Getter<Slot<Config> | undefined>,
	close: () => void,
) => Rendition<Config>;

/**
 * A registered rendition track on a {@link Broadcast}: the catalog slot plus its track.
 *
 * Constructed by {@link Broadcast} via `broadcast.video(name)`, `broadcast.audio(name)`, or
 * `broadcast.text(name)`. The producer sets {@link config} and writes media while {@link track}
 * is available.
 */
export class Rendition<Config> {
	/** The stable catalog ID and initial track name, e.g. `"video/hd"`. */
	readonly name: string;

	/** Which catalog section this rendition lands in. */
	readonly kind: Kind;

	/**
	 * The catalog entry for this rendition, written by its producer (usually an encoder).
	 * `undefined` omits it from the catalog (e.g. while disabled). An identity change ends the
	 * current track and serves the rendition under a fresh catalog `track` name.
	 *
	 * - Video identity uses `codec`, `description`, `container`, `displayAspectWidth`,
	 *   `displayAspectHeight`, and `interlaced`.
	 * - Audio identity uses `codec`, `description`, `container`, `sampleRate`, and `numberOfChannels`.
	 * - Text identity uses `format`, `container`, and `channel`.
	 *
	 * Other fields update the current track in place. The broadcast owns `broadcast` and `track`,
	 * so a config setting either is refused.
	 */
	readonly config = new Signal<Config | undefined>(undefined);

	/** @internal The enabled device supplying stills for this video rendition. */
	capture?: Getter<Capture | undefined>;

	/**
	 * The time between join points the producer holds to, the longest a video or audio rendition's
	 * tracks run between group starts outside a pause, when known: the effective value of an
	 * encoder's `join`, after any rounding to whole frames. Undefined, or not a positive duration,
	 * contributes nothing.
	 *
	 * When the broadcast first lists a video or audio rendition in a network broadcast, it declares
	 * the longest of these as the catalog's `sync.interval`, rounded up to whole milliseconds,
	 * so an HLS or DASH export can cut its segments before any media is encoded. That declaration
	 * is fixed for the network broadcast, so a later change here does not move it.
	 */
	readonly join = new Signal<Duration | undefined>(undefined);

	/**
	 * What the producer has sent under this rendition, written by the producer and reported under
	 * its ID on the broadcast's stats track. Counters are cumulative and a missing one means zero;
	 * `bitrate` is a gauge, absent when unknown. `undefined` leaves the rendition out of the report.
	 */
	readonly stats = new Signal<Stats.RenditionInput | undefined>(undefined);

	/** @internal Why its encoder can't encode, which may not involve the track, such as an invalid setting. */
	readonly failure = new Signal<Error | undefined>(undefined);

	/**
	 * Why it stopped publishing: what its encoder failed with, or what its producer closed {@link track}
	 * with. `undefined` while nothing failed, and again once the encoder recovers.
	 */
	readonly error: Getter<Error | undefined>;

	/**
	 * The open track producer, or `undefined` while the network broadcast is down, after the track
	 * closes, and, for non-audio tracks with the broadcast's `onDemand: "all"`, while no subscriber is attached.
	 * Producers should
	 * encode only while this is set, and only media matching the current {@link config}: a new
	 * identity swaps in a new track.
	 */
	readonly track: Getter<Moq.Track.Producer | undefined>;

	/**
	 * @internal What the producer keeps for this rendition in the current network broadcast, or
	 * `undefined` while there is none. Setting its `error` ends the track.
	 */
	readonly slot: Getter<Slot<Config> | undefined>;

	readonly #close: () => void;
	#closed = false;

	private constructor(
		name: string,
		kind: Kind,
		track: Getter<Moq.Track.Producer | undefined>,
		slot: Getter<Slot<Config> | undefined>,
		close: () => void,
	) {
		this.name = name;
		this.kind = kind;
		this.track = track;
		this.slot = slot;
		this.error = new Derived(
			[this.failure, follow(new Derived([slot], (slot) => slot?.error))],
			(failure, closed) => failure ?? closed,
		);
		this.#close = close;
	}

	static {
		makeRendition = (name, kind, track, slot, close) => new Rendition(name, kind, track, slot, close);
	}

	/**
	 * Unregister: removes the catalog entry and detaches the track. The broadcast keeps the
	 * network track open, so registering the name again continues it. A closed track is
	 * replaced under a fresh catalog `track` name instead. Idempotent.
	 */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#close();
	}
}
