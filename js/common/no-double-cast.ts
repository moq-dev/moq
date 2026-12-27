// Rejects `as unknown as T` in every script Biome covers, outside the shrinking list in
// no-double-cast.allow. The cast hides a shape the compiler never checked, so a fake that drifts from the
// interface it stands in for still compiles. The list stays sorted and names only files that still
// double-cast, so a file's line goes with its last cast and the rule guards it from then on.

import { matchingLines, ratchet, run, splitVue } from "./lint-ratchet.ts";

// Finds nearly every candidate cheaply, so only the files that may double-cast are parsed.
const GAP = String.raw`(?:[\s()]|/\*[\s\S]*?\*/|//.*)+`;
const CAST = new RegExp(String.raw`\bas${GAP}unknown${GAP}as\b`, "g");

/** The 1-based line of each double cast in the source of `path`, outside comments and strings. */
export function doubleCasts(path: string, source: string): number[] {
	if (source.search(CAST) < 0) return [];
	if (!path.endsWith(".vue")) return parsed(path, source);

	const { scripts, template } = splitVue(source);
	const found = [...template.matchAll(CAST)].map(({ index }) => template.slice(0, index).split("\n").length);
	return [...parsed(path, scripts), ...found].sort((a, b) => a - b);
}

function parsed(path: string, source: string): number[] {
	return matchingLines(
		path,
		source,
		(node) =>
			node.type === "TSAsExpression" &&
			node.expression.type === "TSAsExpression" &&
			node.expression.typeAnnotation.type === "TSUnknownKeyword",
	);
}

export function check(root: string): string[] {
	return ratchet(root, {
		allow: "js/common/no-double-cast.allow",
		find: doubleCasts,
		message:
			"Build a typed fake (a *.test-util.ts builder) or parse the value at the boundary instead of double-casting",
		stale: "no longer double-casts",
	});
}

if (import.meta.main) run(check);
