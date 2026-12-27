// The clock and signals implement the timers. Elsewhere, review each library file that uses them.
// A one-shot sleep and a sleep in a polling loop look alike, so review still checks those.
import { matchingLines, ratchet, run, splitVue } from "./lint-ratchet.ts";

const ALLOW = "js/common/no-polling-interval.allow";

function intervals(path: string, source: string): number[] {
	if (!source.includes("interval")) return [];
	if (path.endsWith(".vue")) source = splitVue(source).scripts;
	return matchingLines(path, source, (node) => {
		if (node.type !== "CallExpression" && node.type !== "OptionalCallExpression") return false;
		const { callee } = node;
		if (callee.type === "Identifier") return callee.name === "interval";
		if (callee.type !== "MemberExpression" && callee.type !== "OptionalMemberExpression") return false;
		return callee.computed
			? callee.property.type === "StringLiteral" && callee.property.value === "interval"
			: callee.property.type === "Identifier" && callee.property.name === "interval";
	});
}

export function check(root: string): string[] {
	return ratchet(root, {
		allow: ALLOW,
		include: (path) => /^js\/(?!clock\/|signals\/)[^/]+\/src\//.test(path) && !path.endsWith(".test.ts"),
		find: intervals,
		message: `Learn of state changes through MoQ (a track, announcement, or session verdict) instead of polling. See AGENTS.md and ${ALLOW}`,
		stale: "no longer calls interval",
	});
}

if (import.meta.main) run(check);
