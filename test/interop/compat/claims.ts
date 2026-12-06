import { readFileSync } from "node:fs";

/**
 * A grant member as a prefix. A pattern spells a subtree as `p/**`, the prefix `p`, and `**`, the
 * empty prefix, while a pattern without a wildcard names one exact path, written here as `=p`.
 */
function prefix(pattern: string): string {
	if (pattern === "**") return "";
	if (pattern.endsWith("/**") && !pattern.slice(0, -3).includes("*")) return pattern.slice(0, -3);
	if (pattern.includes("*")) throw new Error(`a wildcard grant: ${pattern}`);
	return `=${pattern}`;
}

/**
 * The scope a supported Rust CLI printed, each grant as prefixes. The current CLI prints the token's
 * JSON payload, spelling each prefix as a subtree pattern. A released CLI prints the claims' Rust
 * Debug form, holding prefixes or patterns.
 */
export function scope(text: string): [string | undefined, string[], string[]] {
	if (text.trimStart().startsWith("{")) {
		const claims = JSON.parse(text);
		const grant = (field: string) => {
			const access = claims[field];
			if (access === undefined) throw new Error(`no ${field} in ${text}`);
			return (Array.isArray(access) ? access : access.path).map(prefix);
		};
		return [claims.root ?? "", grant("publish"), grant("subscribe")];
	}
	// The CLI's internal Access wrapper exposes the same permission paths.
	const compact = text.replace(/\s+/g, "");
	const grant = (field: string) => {
		const block = compact.match(new RegExp(`${field}:(?:Access\\{path:)?(Prefixes|Patterns)\\(\\[(.*?)\\]`));
		if (!block) throw new Error(`no ${field} in ${text}`);
		if (block[1] === "Prefixes") return [...block[2].matchAll(/"([^"]*)"/g)].map((match) => match[1]);
		return [...block[2].matchAll(/Pattern\("([^"]*)"\)/g)].map(([, pattern]) => prefix(pattern));
	};
	return [compact.match(/root:"([^"]*)"/)?.[1], grant("publish"), grant("subscribe")];
}

/**
 * Verify the scope a compat token grants beneath `compat`: by default the `video` subtree to
 * publish and everything to subscribe, else `publish` and `subscribe`, each a comma-separated
 * list of prefixes. A verifier that read a prefix as one exact path fails it.
 */
export function verify(text: string, publish = "video", subscribe = "") {
	const expected = ["compat", publish.split(","), subscribe.split(",")];
	const claims = scope(text);
	if (JSON.stringify(claims) !== JSON.stringify(expected)) {
		throw new Error(`token scope changed: ${JSON.stringify(claims)}`);
	}
}

if (import.meta.main) {
	verify(readFileSync(process.argv[2], "utf8"), process.argv[3], process.argv[4]);
}
