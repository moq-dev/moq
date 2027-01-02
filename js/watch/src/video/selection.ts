import { rotateDimensions } from "@moq/browser/video";
import * as Catalog from "@moq/hang/catalog";
import type { Target } from "./source.ts";
// Automatic selection requires a replacement rendition to fit within this share of the receive rate;
// the playing rendition holds up to the full rate, creating a [bitrate, bitrate / MARGIN] deadband.
export const MARGIN = 0.8;

/** Bitrate cap for rendition selection, with an optional higher hold limit for the active rendition. */
type BitrateBudget = {
	limit: number;
	hold?: { name: string; limit: number };
};

/**
 * A filter that returns matching renditions sorted by preference (most preferred first).
 * Must return at least one rendition.
 */
type RenditionFilter = (entries: [string, Catalog.VideoConfig][]) => string[];

/**
 * Filter and rank renditions by a maximum pixel count.
 * Returns renditions within budget (largest first for best quality).
 * Over-budget and unknown-resolution renditions are excluded.
 * If nothing is within budget, falls back to the single smallest rendition.
 */
function byPixels(target: number): RenditionFilter {
	return (entries) => {
		const within: { name: string; size: number }[] = [];
		const rest: { name: string; size: number }[] = [];

		for (const [name, config] of entries) {
			if (config.codedWidth && config.codedHeight) {
				const size = config.codedWidth * config.codedHeight;
				if (size <= target) {
					within.push({ name, size });
				} else {
					rest.push({ name, size });
				}
			}
		}

		// Best quality within budget
		within.sort((a, b) => b.size - a.size);

		if (within.length > 0) {
			return within.map((e) => e.name);
		}

		// Degrade to smallest over-budget resolution.
		if (rest.length > 0) {
			rest.sort((a, b) => a.size - b.size);
			return [rest[0].name];
		}

		// No entries had resolution metadata, so return all names unranked.
		return entries.map(([name]) => name);
	};
}

/**
 * Filter and rank renditions by maximum dimensions as shown, the coded size turned by `rotation`.
 * Returns renditions whose shown width <= width AND shown height <= height
 * (each cap is optional). Within-budget renditions rank by area (largest first).
 * If nothing fits, falls back to the single smallest over-budget rendition.
 */
function byDimensions(width: number | undefined, height: number | undefined, rotation?: number): RenditionFilter {
	return (entries) => {
		const within: { name: string; size: number }[] = [];
		const rest: { name: string; size: number }[] = [];

		for (const [name, config] of entries) {
			if (!config.codedWidth || !config.codedHeight) continue;
			const size = config.codedWidth * config.codedHeight;
			const shown = rotateDimensions({ width: config.codedWidth, height: config.codedHeight }, rotation);
			const fitsWidth = width == null || shown.width <= width;
			const fitsHeight = height == null || shown.height <= height;
			if (fitsWidth && fitsHeight) {
				within.push({ name, size });
			} else {
				rest.push({ name, size });
			}
		}

		// Best quality within budget
		within.sort((a, b) => b.size - a.size);

		if (within.length > 0) {
			return within.map((e) => e.name);
		}

		// Degrade to smallest over-budget rendition.
		if (rest.length > 0) {
			rest.sort((a, b) => a.size - b.size);
			return [rest[0].name];
		}

		// No entries had resolution metadata, so return all names unranked.
		return entries.map(([name]) => name);
	};
}

/**
 * What selection pays for a rendition, in bits per second: the bitrate it declares, else the larger
 * of what its coded size typically costs ({@link Catalog.Video.expectedBitrate}) and the rate its
 * media was `observed` to need, so a transcoder's unlabelled source is priced before it plays and
 * never below what it sends once it has. Undefined for an unsized rendition never observed.
 */
export function price(config: Catalog.VideoConfig, observed: number | undefined): number | undefined {
	if (config.bitrate !== undefined) return config.bitrate;
	const expected = Catalog.Video.expectedBitrate(config);
	if (expected === undefined || observed === undefined) return expected ?? observed;
	return Math.max(expected, observed);
}

/**
 * Filter and rank renditions by a maximum bitrate budget, each at its {@link price} given the rates
 * `observed` by rendition name.
 * Returns renditions within budget, best first as {@link Catalog.Video.ranked} orders them (largest
 * picture, then highest bitrate), so a wider budget never trades a larger picture for a smaller one
 * that costs more, such as an AV1 source for an H.264 rung.
 * Over-budget renditions, and unpriced ones, are excluded.
 * When `budget.hold` is set, that rendition fits up to its hold limit while replacements must fit `budget.limit`.
 * If nothing is within budget, falls back to the single lowest-bitrate rendition.
 */
function byBitrate(budget: BitrateBudget, observed: ReadonlyMap<string, number>): RenditionFilter {
	return (entries) => {
		const within: [string, Catalog.VideoConfig][] = [];
		const rest: { name: string; bitrate: number }[] = [];

		for (const [name, config] of entries) {
			const bitrate = price(config, observed.get(name));
			if (bitrate === undefined) continue;
			const limit = budget.hold?.name === name ? budget.hold.limit : budget.limit;
			if (bitrate <= limit) {
				within.push([name, config]);
			} else {
				rest.push({ name, bitrate });
			}
		}

		// Best quality within budget
		if (within.length > 0) {
			return Catalog.Video.ranked(Object.fromEntries(within)).map(([name]) => name);
		}

		// Degrade to lowest over-budget bitrate.
		if (rest.length > 0) {
			rest.sort((a, b) => a.bitrate - b.bitrate);
			return [rest[0].name];
		}

		// No entry is priced, so rank them as with no cap.
		return Catalog.Video.ranked(Object.fromEntries(entries)).map(([name]) => name);
	};
}

/** Return the renditions that may be selected: a disabled one has no frames coming. */
export function enabledRenditions(
	renditions: Record<string, Catalog.VideoConfig>,
): Record<string, Catalog.VideoConfig> {
	return Object.fromEntries(Object.entries(renditions).filter(([, config]) => config.enabled !== false));
}

/** Keep only the highest preference: a lower one is a fallback for players that can't decode it. */
function preferredRenditions(renditions: Record<string, Catalog.VideoConfig>): Record<string, Catalog.VideoConfig> {
	const entries = Object.entries(renditions);
	// A loop, not `Math.max(...)`: a catalog's rendition count can exceed the argument limit.
	const top = entries.reduce((top, [, config]) => Math.max(top, config.preference ?? 0), Number.NEGATIVE_INFINITY);
	return Object.fromEntries(entries.filter(([, config]) => (config.preference ?? 0) === top));
}

/**
 * Keep the renditions shown in the target box's orientation: a square or unsized one matches
 * either, and when none match, or the box is square or unsized, every rendition stays.
 */
function orientedRenditions(
	section: Catalog.Video | undefined,
	renditions: Record<string, Catalog.VideoConfig>,
	target: Target | undefined,
): Record<string, Catalog.VideoConfig> {
	if (target?.width == null || target.height == null) return renditions;
	const viewport = Catalog.Orientation.of(target.width, target.height);
	if (!viewport) return renditions;
	const shape = section ?? { renditions };
	const kept = Object.entries(renditions).filter(
		([, config]) => (Catalog.Video.orientation(shape, config) ?? viewport) === viewport,
	);
	return kept.length > 0 ? Object.fromEntries(kept) : renditions;
}

/** Whether the target names a rendition it can have, which overrides automatic selection. */
export function pinned(available: Record<string, Catalog.VideoConfig>, target: Target | undefined): boolean {
	return !!target?.name && Object.hasOwn(available, target.name);
}

/** Whether the receive rate steers selection: not with nothing to select, or a pinned rendition or bitrate. */
export function steers(available: Record<string, Catalog.VideoConfig>, target: Target | undefined): boolean {
	if (Object.keys(available).length === 0) return false;
	return !pinned(available, target) && target?.bitrate === undefined;
}

// Pick among the enabled renditions, given the receive rate, the rates each rendition's media was
// observed to need, and the currently playing rendition if known.
export function choose(
	section: Catalog.Video | undefined,
	available: Record<string, Catalog.VideoConfig>,
	target: Target | undefined,
	rate: number | undefined,
	observed: ReadonlyMap<string, number>,
	current?: string,
): string | undefined {
	if (target?.name && Object.hasOwn(available, target.name)) return target.name;
	if (Object.keys(available).length === 0) return undefined;

	let bitrate: BitrateBudget | undefined;
	if (target?.bitrate != null) {
		bitrate = { limit: target.bitrate };
	} else if (rate != null && steers(available, target)) {
		bitrate = {
			limit: Math.round(rate * MARGIN),
			hold: current !== undefined ? { name: current, limit: rate } : undefined,
		};
	}

	// Orientation first, so a lower preference ranks a broadcast's secondary orientation
	// rather than dropping it as a decode fallback.
	return select(
		preferredRenditions(orientedRenditions(section, available, target)),
		target,
		bitrate,
		section?.rotation,
		observed,
	);
}

/**
 * The renditions eligible under `target`'s orientation, preference, and picture caps, before
 * bitrate selection. Matches the pre-bitrate stages of {@link choose}.
 */
export function eligible(
	section: Catalog.Video | undefined,
	available: Record<string, Catalog.VideoConfig>,
	target: Target | undefined,
): Record<string, Catalog.VideoConfig> {
	if (target?.name && Object.hasOwn(available, target.name)) return { [target.name]: available[target.name] };
	const pool = preferredRenditions(orientedRenditions(section, available, target));
	return Object.fromEntries(capped(Object.entries(pool), target, section?.rotation));
}

function capped(
	entries: [string, Catalog.VideoConfig][],
	target: Target | undefined,
	rotation: number | undefined,
): [string, Catalog.VideoConfig][] {
	if (entries.length <= 1) return entries;

	const caps: RenditionFilter[] = [];
	if (target?.pixels != null) {
		caps.push(byPixels(target.pixels));
	}
	if (target?.width != null || target?.height != null) {
		caps.push(byDimensions(target.width, target.height, rotation));
	}

	if (caps.length === 0) return entries;
	const rankings = caps.map((cap) => cap(entries));
	const sets = rankings.map((ranking) => new Set(ranking));
	let kept = rankings[0].filter((name) => sets.every((set) => set.has(name)));
	if (kept.length === 0) {
		console.warn("conflicting rendition filters, using the first ranking's preferred rendition");
		kept = [rankings[0][0]];
	}
	const names = new Set(kept);
	return entries.filter(([name]) => names.has(name));
}

/**
 * Select the best rendition: the picture caps first, then the bitrate budget among what they keep.
 *
 * Each picture cap keeps the renditions that fit it (or its single fallback), and a rendition must
 * pass every cap; if the caps keep nothing in common, the first cap's best rendition stands. The
 * bitrate budget then takes the best of those it affords, or the cheapest priced one. Capping the
 * picture before the price means a wider budget never selects a smaller picture: a rendition the
 * caps exclude can't push the choice down to a cheaper one they keep.
 */
function select(
	renditions: Record<string, Catalog.VideoConfig>,
	target: Target | undefined,
	bitrate: BitrateBudget | undefined,
	rotation: number | undefined,
	observed: ReadonlyMap<string, number>,
): string | undefined {
	const entries = Object.entries(renditions);
	if (entries.length === 0) return undefined;
	if (entries.length === 1) return entries[0][0];

	const kept = capped(entries, target, rotation);
	if (bitrate != null) {
		return byBitrate(bitrate, observed)(kept)[0];
	}
	// No budget: the same rank as Rust's single-rendition egresses.
	return Catalog.Video.ranked(Object.fromEntries(kept))[0][0];
}
