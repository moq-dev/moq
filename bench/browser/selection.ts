/** Which parts of the suite a run covered, so a focused report cannot pass for a full one. */

/** Every scenario the driver runs against the relay. */
export const SCENARIOS = ["transport", "cmaf", "media", "racing", "stats"];

export interface Selection {
	scenarios: string[];
	/** The in-memory microbenchmarks that passed before the driver started. */
	micro: { ran: boolean; benchmarks: string[] };
}

/** Parse the driver's comma-separated `--scenarios` and `--micro`; an empty `micro` means none ran. */
export function selection(scenarios: string, micro: string): Selection {
	const names = [...new Set(scenarios.split(","))];
	for (const name of names) if (!SCENARIOS.includes(name)) throw new Error(`unknown scenario: ${name}`);
	const benchmarks = micro ? micro.split(",") : [];
	return { scenarios: names, micro: { ran: benchmarks.length > 0, benchmarks } };
}
