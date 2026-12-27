import { expect, test } from "bun:test";
import { SCENARIOS, selection } from "./selection.ts";

test("a focused run reports that no microbenchmark ran", () => {
	expect(selection("media", "")).toEqual({ scenarios: ["media"], micro: { ran: false, benchmarks: [] } });
});

test("a full run lists its microbenchmarks", () => {
	expect(selection(SCENARIOS.join(","), "frames,drift")).toEqual({
		scenarios: SCENARIOS,
		micro: { ran: true, benchmarks: ["frames", "drift"] },
	});
});

test("rejects names the driver does not run", () => {
	for (const scenarios of ["", "media,", "micro", "media,nope"])
		expect(() => selection(scenarios, "")).toThrow("unknown scenario");
});
