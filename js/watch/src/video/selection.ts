import * as Catalog from "@moq/hang/catalog";
import { rotateDimensions } from "@moq/video";
import type { Target } from "./source.ts";
// Automatic selection spends at most this share of the receive rate, to avoid oscillation.
export const MARGIN = 0.8;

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
 * Filter and rank renditions by a maximum bitrate budget.
 * A rendition's bitrate is the one it declares, else what its coded size typically costs
 * ({@link Catalog.Video.expectedBitrate}), so a transcoder's unlabelled source is still priced.
 * Returns renditions within budget, best first as {@link Catalog.Video.ranked} orders them (largest
 * picture, then highest bitrate), so a wider budget never trades a larger picture for a smaller one
 * that costs more, such as an AV1 source for an H.264 rung.
 * Over-budget renditions, and unsized ones that declare no bitrate, are excluded.
 * If nothing is within budget, falls back to the single lowest-bitrate rendition.
 */
function byBitrate(target: number): RenditionFilter {
	return (entries) => {
		const within: [string, Catalog.VideoConfig][] = [];
		const rest: { name: string; bitrate: number }[] = [];

		for (const [name, config] of entries) {
			const bitrate = Catalog.Video.expectedBitrate(config);
			if (bitrate === undefined) continue;
			if (bitrate <= target) {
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

		// No entries had bitrate metadata, so return all names unranked.
		return entries.map(([name]) => name);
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

/** Whether the receive rate steers selection: not with nothing to select, or a pinned rendition or bitrate. */
export function steers(available: Record<string, Catalog.VideoConfig>, target: Target | undefined): boolean {
	if (Object.keys(available).length === 0) return false;
	return !(target?.name && Object.hasOwn(available, target.name)) && target?.bitrate === undefined;
}

// Pick among the enabled renditions, given the receive rate if known.
export function choose(
	section: Catalog.Video | undefined,
	available: Record<string, Catalog.VideoConfig>,
	target: Target | undefined,
	rate: number | undefined,
): string | undefined {
	if (target?.name && Object.hasOwn(available, target.name)) return target.name;
	if (Object.keys(available).length === 0) return undefined;

	if (rate != null && steers(available, target)) {
		target = { ...target, bitrate: Math.round(rate * MARGIN) };
	}

	// Orientation first, so a lower preference ranks a broadcast's secondary orientation
	// rather than dropping it as a decode fallback.
	return select(preferredRenditions(orientedRenditions(section, available, target)), target, section?.rotation);
}

/**
 * Select the best rendition using a generic filter system.
 *
 * Each enabled filter returns matching renditions sorted by preference.
 * The first rendition present in every filter's output is selected.
 * If the rankings conflict, the first ranking's best rendition is selected.
 */
function select(
	renditions: Record<string, Catalog.VideoConfig>,
	target: Target | undefined,
	rotation: number | undefined,
): string | undefined {
	const entries = Object.entries(renditions);
	if (entries.length === 0) return undefined;
	if (entries.length === 1) return entries[0][0];

	// Build enabled filters based on the target.
	const filters: RenditionFilter[] = [];

	if (target?.pixels != null) {
		filters.push(byPixels(target.pixels));
	}
	if (target?.width != null || target?.height != null) {
		filters.push(byDimensions(target.width, target.height, rotation));
	}
	if (target?.bitrate != null) {
		filters.push(byBitrate(target.bitrate));
	}

	// No cap: the same rank as Rust's single-rendition egresses.
	if (filters.length === 0) {
		return Catalog.Video.ranked(renditions)[0][0];
	}

	// Run each filter to get ranked preference lists.
	const rankings = filters.map((f) => f(entries));

	// Select the first rendition (in the first ranking's order) present in all rankings.
	const sets = rankings.map((r) => new Set(r));

	for (const name of rankings[0]) {
		if (sets.every((s) => s.has(name))) {
			return name;
		}
	}

	console.warn("conflicting rendition filters, using the first ranking's preferred rendition");
	return rankings[0][0];
}
