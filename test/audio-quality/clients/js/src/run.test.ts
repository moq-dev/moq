import { expect, test } from "bun:test";
import { matrix } from "./matrix.ts";

test("a row whose path changes must play beyond the change", () => {
	for (const profile of ["step", "congestion"]) {
		for (const duration of ["20", "30"]) {
			expect(() => matrix({ profiles: [profile], duration })).toThrow(`must exceed ${profile}'s change`);
		}
		expect(matrix({ profiles: [profile], duration: "31" }).rows).toContain(`chromium-opus-48000-${profile}`);
	}
});

test("short steady rows remain supported", () => {
	expect(matrix({ profiles: ["mild"], duration: "20" }).duration).toBe(20);
});

test("the nightly matrix includes every profile whose path changes", () => {
	const rows = matrix({}).rows.filter((row) => row.startsWith("chromium-"));
	expect(rows).toHaveLength(14);
	for (const profile of ["bursty", "step", "congestion"]) {
		expect(rows.filter((row) => row.endsWith(`-${profile}`))).toHaveLength(2);
	}
});

test("the A/V rows play in the browser only, beyond each profile's last rate change", () => {
	// Without a duration, an A/V profile plays long enough to cover its last change.
	expect(matrix({ profiles: "av", runtimes: ["chromium", "native"] })).toEqual({
		duration: 85,
		rows: [
			"chromium-opus-48000-av-bloat",
			"chromium-aac-44100-av-bloat",
			"chromium-opus-48000-av-staircase",
			"chromium-aac-44100-av-staircase",
			"chromium-opus-48000-av-wifi",
			"chromium-aac-44100-av-wifi",
		],
		traces: [],
	});
	expect(() => matrix({ profiles: ["av-staircase"], duration: "66" })).toThrow(
		"must exceed av-staircase's change, which ends by 66s",
	);
});
