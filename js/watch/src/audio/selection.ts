import * as Catalog from "@moq/hang/catalog";
import type { Target } from "./source.ts";

const CONTAINER_ORDER = ["legacy", "loc", "cmaf", "raw", "cts"];

/** Choose an enabled audio rendition by name, language and container. @internal */
export function choose(
	renditions: Record<string, Catalog.AudioConfig>,
	target: Target | undefined,
	languages: readonly string[],
): string | undefined {
	// An enabled name wins even when the viewer opted into a secondary track.
	if (
		target?.name !== undefined &&
		Object.hasOwn(renditions, target.name) &&
		renditions[target.name].enabled !== false
	)
		return target.name;

	// Within a container keep the catalog's preference and quality order.
	const ranked = Catalog.Audio.ranked(renditions);
	const requested = target?.lang?.toLowerCase();
	let optIn: string | undefined;
	const byLanguage = new Map<string | undefined, string>();
	for (const kind of CONTAINER_ORDER) {
		for (const [name, config] of ranked) {
			if (config.enabled === false || config.container.kind !== kind) continue;
			const language = config.lang?.toLowerCase();
			if (config.autoselect === false) {
				if (requested !== undefined && language === requested) optIn ??= name;
				continue;
			}
			if (requested !== undefined && language === requested) return name;
			if (!byLanguage.has(language)) byLanguage.set(language, name);
		}
	}
	if (optIn !== undefined) return optIn;

	for (const preferred of languages) {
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
