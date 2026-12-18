/**
 * Reading a broadcast's latest thumbnail still on demand.
 * @module
 */

import { Thumbnail } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { Broadcast } from "./broadcast.ts";

// Image formats every supported browser decodes in an `<img>` or `createImageBitmap`.
const DECODABLE = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

/** Whether every supported browser decodes `mime` in an `<img>`: PNG, JPEG, WebP, and GIF. */
export function decodable(mime: string): boolean {
	return DECODABLE.has(mime);
}

// A still's track and publisher. Each request for a referenced broadcast hands out a fresh handle,
// so the publisher is its path and route incarnation, which handles to one stream share; a handle
// no origin resolved has neither, and stands for itself.
type From = { path: Moq.Path.Valid; publisher: unknown; track: string };

function source(broadcast: Moq.Broadcast.Consumer, track: string): From {
	return { path: broadcast.path, publisher: broadcast.incarnation ?? broadcast, track };
}

/** Signals the source reads. */
export type SourceInput = {
	/** The broadcast to read stills from. */
	broadcast: Getter<Broadcast | undefined>;

	/**
	 * Whether to read a still. Each time it turns true, the latest still available is read, which
	 * may be one cached or already in flight, and the subscription released, so a disabled or idle
	 * source holds no subscription. Defaults to true.
	 */
	enabled: Getter<boolean>;

	/** The pixel box the still is shown in, choosing the rendition; see `Catalog.Thumbnail.select`. */
	box: Getter<Catalog.ThumbnailBox | undefined>;

	/** Whether the caller decodes a still's `mime`. Defaults to {@link decodable}. */
	supported: Getter<(mime: string) => boolean>;
};

/** Constructor options for {@link Source}. */
export type SourceProps = Inputs<SourceInput>;

/** Signals the source derives. */
export type SourceOutput = {
	/**
	 * The chosen rendition's ID and config, whether or not enabled, or undefined when the broadcast
	 * offers no still the caller decodes. Nothing is subscribed for a broadcast without one.
	 */
	selected: Getter<[string, Catalog.ThumbnailConfig] | undefined>;

	/**
	 * The latest still read, typed with its rendition's `mime`. Kept while disabled, so a viewer can
	 * show it again at once, and cleared once no rendition is selected, the broadcast changes, or a
	 * read finds the still's track or publisher changed.
	 */
	image: Getter<Blob | undefined>;
};

/**
 * Reads the latest still from a broadcast's `thumbnail` catalog section on demand, without
 * subscribing to its video or audio.
 */
export class Source {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<SourceInput>;

	readonly #out = {
		selected: new Signal<[string, Catalog.ThumbnailConfig] | undefined>(undefined),
		image: new Signal<Blob | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<SourceOutput> = this.#out;

	// Where the image was read from, so a read from elsewhere drops it before waiting on its own.
	#from?: From;

	#signals = new Effect();

	constructor(props?: SourceProps) {
		this.in = {
			broadcast: getter(props?.broadcast),
			enabled: getter(props?.enabled ?? true),
			box: getter(props?.box),
			supported: getter(props?.supported ?? decodable),
		};

		this.#signals.run(this.#runSource.bind(this));
		this.#signals.run(this.#runSelected.bind(this));
		this.#signals.run(this.#runRead.bind(this));
	}

	// A still belongs to the broadcast it was read from, so a new input or a new publisher identity
	// clears it, whether or not enabled.
	#runSource(effect: Effect): void {
		const broadcast = effect.get(this.in.broadcast);
		if (broadcast) effect.get(broadcast.out.active);
		effect.cleanup(() => this.#out.image.set(undefined));
	}

	#runSelected(effect: Effect): void {
		const broadcast = effect.get(this.in.broadcast);
		const renditions = broadcast ? effect.get(broadcast.out.catalog)?.thumbnail?.renditions : undefined;
		const selected = Catalog.Thumbnail.select(renditions, effect.get(this.in.box), effect.get(this.in.supported));
		// Deep equality keeps an unrelated catalog update from reading again.
		this.#out.selected.set(selected);
		if (!selected) this.#out.image.set(undefined);
	}

	#runRead(effect: Effect): void {
		const values = effect.getAll([this.in.enabled, this.in.broadcast, this.#out.selected]);
		if (!values) return;
		const [, broadcast, [id, config]] = values;

		const active = broadcast.relativeBroadcast(effect, config.broadcast);
		if (!active) return;

		// A still from another track or publisher, such as a replaced sibling, is not this one's.
		const from = source(active, Catalog.track(config, id));
		const prior = this.#from;
		if (!prior || prior.path !== from.path || prior.publisher !== from.publisher || prior.track !== from.track) {
			this.#out.image.set(undefined);
		}

		const consumer = new Thumbnail.Consumer(active.track(from.track));
		effect.cleanup(() => consumer.close());
		effect.spawn(async () => {
			try {
				const still = await consumer.latest();
				// A read the effect moved past, such as to another broadcast, is not this one's still.
				if (still && !effect.abort.aborted) {
					// A copy, since a Blob takes only bytes backed by a plain ArrayBuffer.
					this.#out.image.set(new Blob([still.payload.slice()], { type: config.mime }));
					this.#from = from;
				}
			} catch (err) {
				console.warn("thumbnail: failed to read a still", id, err);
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
