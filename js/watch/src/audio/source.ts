import { Duration } from "@moq/clock";
import type * as Catalog from "@moq/hang/catalog";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { Broadcast } from "../broadcast.ts";
import { SupportProbe } from "../support-probe.ts";
import { decoderConfigKey } from "./config.ts";
import { supported } from "./supported.ts";

/** What the viewer wants from the audio rendition. */
export type Target = {
	/** Prefer this rendition by name when it is enabled and supported. */
	name?: string;

	/** Prefer this exact BCP-47 language tag when the named rendition is unavailable or unset. */
	lang?: string;
};

/** Signals the source reads. */
export type SourceInput = {
	broadcast: Getter<Broadcast | undefined>;

	// The desired audio rendition or language.
	target: Getter<Target | undefined>;
};

/** Constructor options for {@link Source}. */
export type SourceProps = Inputs<SourceInput>;

/** Signals the source derives. */
export type SourceOutput = {
	catalog: Getter<Catalog.Audio | undefined>;
	available: Getter<Record<string, Catalog.AudioConfig>>;

	// Why no rendition can be chosen, or undefined while healthy or still probing. A
	// `NotSupportedError` means the browser can decode none of the catalog's renditions.
	error: Getter<Error | undefined>;

	track: Getter<string | undefined>;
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
	#probe = new SupportProbe<Catalog.AudioConfig>("audio", { supported, key: decoderConfigKey });

	readonly #out = {
		catalog: new Signal<Catalog.Audio | undefined>(undefined),
		available: new Signal<Record<string, Catalog.AudioConfig>>({}),
		error: this.#probe.error,
		track: new Signal<string | undefined>(undefined),
		config: new Signal<Catalog.AudioConfig | undefined>(undefined),
		jitter: new Signal<Duration | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<SourceOutput> = this.#out;
	/** Whether rendition support is still being resolved. @internal */
	readonly pending: Getter<boolean> = this.#probe.pending;

	#signals = new Effect();

	constructor(props?: SourceProps) {
		this.in = {
			broadcast: getter(props?.broadcast),
			target: getter(props?.target),
		};

		this.#signals.run(this.#runCatalog.bind(this));
		this.#signals.run(this.#runSupported.bind(this));
		this.#signals.run(this.#runSelected.bind(this));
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
		this.#probe.run(effect, renditions, (available) => this.#out.available.set(available));
	}

	#runSelected(effect: Effect): void {
		const target = effect.get(this.in.target);

		// A disabled rendition has no frames coming, so it is never selected, even by name.
		const available = Object.fromEntries(
			Object.entries(effect.get(this.#out.available)).filter(([, config]) => config.enabled !== false),
		);

		const track =
			target?.name !== undefined && Object.hasOwn(available, target.name)
				? target.name
				: this.#select(available, target?.lang);
		if (track === undefined) return;

		const config = available[track];
		effect.set(this.#out.track, track);
		effect.set(this.#out.config, config);
		effect.set(this.#out.jitter, config.jitter !== undefined ? Duration.millis(config.jitter) : undefined);
	}

	#select(renditions: Record<string, Catalog.AudioConfig>, lang?: string): string | undefined {
		const entries = Object.entries(renditions);
		const byLanguage = new Map<string | undefined, string>();
		// Raw and CTS time frames by the transport alone, so they are picked only when nothing else fits.
		for (const kind of ["legacy", "loc", "cmaf", "raw", "cts"]) {
			for (const [name, config] of entries) {
				if (config.container.kind !== kind) continue;
				const language = config.lang?.toLowerCase();
				if (!byLanguage.has(language)) byLanguage.set(language, name);
			}
		}

		const requested = lang === undefined ? undefined : byLanguage.get(lang.toLowerCase());
		if (requested !== undefined) return requested;

		for (const preferred of globalThis.navigator?.languages ?? []) {
			// RFC 4647 lookup tries the exact tag, then strips trailing subtags including any
			// extension singleton left at the end.
			let tag = preferred.toLowerCase();
			while (tag) {
				const match = byLanguage.get(tag);
				if (match !== undefined) return match;
				for (const [language, name] of byLanguage) {
					if (language?.startsWith(`${tag}-`)) return name;
				}
				const shorter = tag.replace(/(?:-[a-z0-9])?-[^-]+$/, "");
				if (shorter === tag) break;
				tag = shorter;
			}
		}
		return byLanguage.values().next().value;
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}
