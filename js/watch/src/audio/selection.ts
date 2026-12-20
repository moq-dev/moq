import type * as Catalog from "@moq/hang/catalog";
import type { Target } from "./source.ts";
/** Choose an enabled audio rendition by name, language and container. @internal */
export function choose(
	renditions: Record<string, Catalog.AudioConfig>,
	target: Target | undefined,
	languages: readonly string[],
): string | undefined {
	// A disabled rendition has no frames coming, so it is never selected, even by name.
	const available = Object.fromEntries(Object.entries(renditions).filter(([, config]) => config.enabled !== false));

	return target?.name !== undefined && Object.hasOwn(available, target.name)
		? target.name
		: select(available, target?.lang, languages);
}
function select(
	renditions: Record<string, Catalog.AudioConfig>,
	lang: string | undefined,
	languages: readonly string[],
): string | undefined {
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
