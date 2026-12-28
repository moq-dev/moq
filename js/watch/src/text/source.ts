import type * as Catalog from "@moq/hang/catalog";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { BroadcastReader } from "../broadcast.ts";
import type { Origin } from "../sync.ts";

// The cue formats the renderer knows how to display. Renditions in any other format (e.g. "ttml")
// are still listed in `available` for a picker, but selecting one warns and renders nothing.
const FORMATS = new Set(["vtt", "utf8", "transcript", "cea608"]);

// The containers the renderer reads a cue payload from.
const CONTAINERS = new Set(["legacy", "loc", "raw", "cts"]);

/** Allow late recognition results before the publisher advertises a rendition delay.
 * @internal
 */
export const DEFAULT_DELAY_MS = 3000;

/** Whether the renderer can display a text rendition: it knows the cue format and reads the container. */
export function renderable(config: Catalog.TextConfig): boolean {
	return FORMATS.has(config.format) && CONTAINERS.has(config.container.kind);
}

/** Signals the source reads. */
export type SourceInput = {
	/** The broadcast to read captions from. */
	broadcast: Getter<BroadcastReader | undefined>;

	/** The selected caption rendition ID, or `undefined` for off (the default; captions are opt-in). */
	target: Getter<string | undefined>;
};

/** Constructor options for {@link Source}. */
export type SourceProps = Inputs<SourceInput>;

/** Signals the source derives. */
export type SourceOutput = {
	/** The catalog text section, or undefined when the broadcast publishes no captions. */
	catalog: Getter<Catalog.Text | undefined>;

	/** Every text rendition, keyed by rendition ID, for a picker to list. */
	available: Getter<Record<string, Catalog.TextConfig>>;

	/** The selected rendition ID, or undefined when off or not found. */
	track: Getter<string | undefined>;
	/** The selected rendition's config, whose `track` names the track it reads. */
	config: Getter<Catalog.TextConfig | undefined>;
};

/**
 * Selects a caption rendition from the catalog `text` section.
 *
 * Unlike audio/video there is no support probe and no automatic selection: captions are opt-in, so
 * nothing is chosen until `target` names a track. The {@link Renderer} consumes whatever it picks.
 */
export class Source {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<SourceInput>;

	readonly #out = {
		catalog: new Signal<Catalog.Text | undefined>(undefined),
		available: new Signal<Record<string, Catalog.TextConfig>>({}),
		track: new Signal<string | undefined>(undefined),
		config: new Signal<Catalog.TextConfig | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<SourceOutput> = this.#out;
	// The broadcast and timeline origin of the catalog `available` came from.
	readonly #available = new Signal<{ from?: BroadcastReader; origin?: Origin }>({});
	readonly #origin = new Signal<Origin | undefined>(undefined);
	/** The timeline origin of the catalog the selection came from, set with it. @internal */
	readonly origin: Getter<Origin | undefined> = this.#origin;
	readonly #from = new Signal<BroadcastReader | undefined>(undefined);
	/** The broadcast whose catalog the selection came from, set with it. @internal */
	readonly from: Getter<BroadcastReader | undefined> = this.#from;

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
		const catalog = broadcast ? effect.get(broadcast.out.catalog)?.text : undefined;

		effect.set(this.#out.catalog, catalog);
		this.#out.available.set(catalog?.renditions ?? {});
		this.#available.set({ from: broadcast, origin: broadcast && effect.get(broadcast.origin) });
	}

	#runSelected(effect: Effect): void {
		const available = effect.get(this.#out.available);
		const { from, origin } = effect.get(this.#available);
		effect.set(this.#from, from);
		effect.set(this.#origin, origin);
		const target = effect.get(this.in.target);

		const config = target ? available[target] : undefined;
		if (!target || !config) {
			effect.set(this.#out.track, undefined);
			effect.set(this.#out.config, undefined);
			return;
		}

		if (!renderable(config)) {
			const { container } = config;
			const kind = container.kind === "unknown" ? container.raw.kind : container.kind;
			console.warn(
				`captions: unsupported format ${JSON.stringify(config.format)} or container ${JSON.stringify(kind)} for track ${target}`,
			);
		}

		effect.set(this.#out.track, target);
		effect.set(this.#out.config, config);
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}
