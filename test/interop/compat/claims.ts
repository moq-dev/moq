import { readFileSync } from "node:fs";

/** TEMPORARY MIGRATION: normalize the subtree patterns 0.22 prints until the 0.24 cut. */
function prefix(text: string): string {
	if (text === "**") return "";
	const bare = text.length > 3 && text.endsWith("/**") ? text.slice(0, -3) : text;
	if (bare.includes("*")) throw new Error(`a wildcard grant: ${text}`);
	return bare;
}

/** The scope a supported Rust CLI printed, each grant as prefixes. */
export function scope(text: string): [string | undefined, string[], string[]] {
	const claims = JSON.parse(text);
	const grant = (field: string) => {
		const access = claims[field];
		if (access === undefined) throw new Error(`no ${field} in ${text}`);
		return (Array.isArray(access) ? access : access.path).map(prefix);
	};
	return [claims.root ?? "", grant("publish"), grant("subscribe")];
}

/**
 * Verify the scope a compat token grants beneath `compat`: by default the `video` subtree to
 * publish and everything to subscribe, else `publish` and `subscribe`, each a comma-separated
 * list of prefixes.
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
