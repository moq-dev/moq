/**
 * Thumbnail previews: select a still image rendition from the catalog and read its stills, without
 * subscribing to any video or audio.
 *
 * @module
 */

import { Thumbnail } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { BroadcastReader } from "./broadcast.ts";

// The image formats every supported browser decodes in an `<img>` or `createImageBitmap`.
const DECODABLE = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

/** Signals the source reads. */
export type SourceInput = {
	/** The broadcast to read stills from. */
	broadcast: Getter<BroadcastReader | undefined>;

	/**
	 * The pixel box the still is shown in: the smallest image covering it is selected, or the
	 * largest when none does. Unset selects the smallest.
	 */
	target: Getter<Catalog.ThumbnailBox | undefined>;
};

/** Constructor options for {@link Source}. */
export type SourceProps = Inputs<SourceInput>;

/** Signals the source derives. */
export type SourceOutput = {
	/** The catalog's thumbnail section, or undefined when the broadcast publishes no stills. */
	catalog: Getter<Catalog.Thumbnail | undefined>;
	/** The renditions every supported browser can decode, keyed by ID. */
	available: Getter<Record<string, Catalog.ThumbnailConfig>>;
	/** A `NotSupportedError` when the catalog lists stills but none is decodable. */
	error: Getter<Error | undefined>;

	/** The selected rendition's ID, or undefined without a decodable still. */
	track: Getter<string | undefined>;
	/** The selected rendition's config, whose `track` names the track it reads. */
	config: Getter<Catalog.ThumbnailConfig | undefined>;
};

/**
 * Selects a still from the catalog `thumbnail` section, subscribing to nothing itself. The
 * {@link Reader} reads whichever rendition it picks.
 */
export class Source {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<SourceInput>;

	readonly #out = {
		catalog: new Signal<Catalog.Thumbnail | undefined>(undefined),
		available: new Signal<Record<string, Catalog.ThumbnailConfig>>({}),
		error: new Signal<Error | undefined>(undefined),
		track: new Signal<string | undefined>(undefined),
		config: new Signal<Catalog.ThumbnailConfig | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<SourceOutput> = this.#out;

	#signals = new Effect();

	constructor(props?: SourceProps) {
		this.in = {
			broadcast: getter(props?.broadcast),
			target: getter(props?.target),
		};

		this.#signals.run(this.#runCatalog.bind(this));
		this.#signals.run(this.#runSelected.bind(this));
	}

	#runCatalog(effect: Effect): void {
		const broadcast = effect.get(this.in.broadcast);
		const catalog = broadcast && effect.get(broadcast.out.catalog)?.thumbnail;
		const listed = Object.entries(catalog?.renditions ?? {});
		const available = listed.filter(([, config]) => DECODABLE.has(config.mime));
		this.#out.catalog.set(catalog);
		this.#out.available.set(Object.fromEntries(available));
		this.#out.error.set(
			listed.length > 0 && available.length === 0
				? new DOMException("no supported thumbnail renditions", "NotSupportedError")
				: undefined,
		);
	}

	#runSelected(effect: Effect): void {
		const available = effect.get(this.#out.available);
		const selected = Catalog.Thumbnail.select(available, effect.get(this.in.target), () => true);
		this.#out.track.set(selected?.[0]);
		this.#out.config.set(selected?.[1]);
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}

/** Signals the reader reads. */
export type ReaderInput = {
	/**
	 * Whether to subscribe. Each time it turns true the latest still is read and a fresh one asked
	 * for, and while it is false nothing is subscribed. Defaults to true.
	 */
	enabled: Getter<boolean>;
};

/** Constructor properties for {@link Reader}. */
export type ReaderProps = Inputs<ReaderInput> & {
	/** Thumbnail rendition selector. */
	source: Source;
};

/** Signals the reader derives. */
export type ReaderOutput = {
	/**
	 * The newest still read, typed with its rendition's `mime`. Kept while disabled, so a viewer can
	 * show it again at once, and cleared once no rendition is selected, the broadcast changes, or a
	 * read finds the still's track or publisher changed.
	 */
	image: Getter<Blob | undefined>;
	/** Why the current read failed, cleared when the reader reads again or is disabled. */
	error: Getter<Error | undefined>;
};

// A still's track and publisher. Each request for a referenced broadcast hands out a fresh handle,
// so the publisher is its path and route incarnation, which handles to one stream share; a handle
// no origin resolved has neither, and stands for itself.
type From = { path: Moq.Path.Valid; publisher: unknown; track: string };

/**
 * Reads the live still a {@link Source} selects, then each newer one the publisher makes. Holding
 * it enabled doesn't make the publisher sample more: only joins and refreshes do.
 */
export class Reader {
	/** The source picking the thumbnail track. */
	readonly source: Source;
	/** The wired inputs, read-only. */
	readonly in: Readonlys<ReaderInput>;

	readonly #out = {
		image: new Signal<Blob | undefined>(undefined),
		error: new Signal<Error | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<ReaderOutput> = this.#out;

	// What a read depends on, so other catalog updates, such as a new size, never restart it.
	readonly #selection: Getter<{ broadcast?: Moq.Path.Relative; track: string; mime: string } | undefined>;
	// Where the image was read from, so a read from elsewhere drops it before waiting on its own.
	#from?: From;

	#signals = new Effect();

	constructor(props: ReaderProps) {
		this.source = props.source;
		this.in = { enabled: getter(props.enabled ?? true) };

		this.#selection = this.#signals.computed((effect) => {
			const values = effect.getAll([this.source.out.track, this.source.out.config]);
			if (!values) return undefined;
			const [id, config] = values;
			return { broadcast: config.broadcast, track: Catalog.track(config, id), mime: config.mime };
		});
		this.#signals.run(this.#runClear.bind(this));
		this.#signals.run(this.#runRead.bind(this));
	}

	// A still belongs to the broadcast it was read from, so a new input or a new publisher identity
	// clears it, whether or not enabled.
	#runClear(effect: Effect): void {
		const broadcast = effect.get(this.source.in.broadcast);
		if (broadcast) effect.get(broadcast.out.active);
		if (!effect.get(this.source.out.track)) return;
		effect.cleanup(() => this.#out.image.set(undefined));
	}

	#runRead(effect: Effect): void {
		const values = effect.getAll([this.in.enabled, this.source.in.broadcast, this.#selection]);
		if (!values) return;
		const [, broadcast, { broadcast: rel, track, mime }] = values;

		const active = broadcast.relativeBroadcast(effect, rel);
		if (!active) return;

		// A still from another track or publisher, such as a replaced sibling, is not this one's.
		const from: From = { path: active.path, publisher: active.incarnation ?? active, track };
		const prior = this.#from;
		if (prior?.path !== from.path || prior.publisher !== from.publisher || prior.track !== track) {
			this.#out.image.set(undefined);
		}

		const consumer = new Thumbnail.Consumer(active.track(track));
		effect.cleanup(() => consumer.close());
		effect.cleanup(() => this.#out.error.set(undefined));
		// Captured once: a rerun swaps in a fresh signal, which this read must not see.
		const signal = effect.abort;
		effect.spawn(async () => {
			try {
				for (;;) {
					const still = await consumer.next();
					// A read the effect moved past, such as to another broadcast, is not this one's still.
					if (!still || signal.aborted) return;
					// A copy, since a Blob takes only bytes backed by a plain ArrayBuffer.
					this.#out.image.set(new Blob([still.payload.slice()], { type: mime }));
					this.#from = from;
				}
			} catch (err) {
				if (!signal.aborted) this.#out.error.set(err instanceof Error ? err : new Error(String(err)));
			} finally {
				consumer.close();
			}
		});
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}
