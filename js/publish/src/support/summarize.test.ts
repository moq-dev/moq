import { expect, test } from "bun:test";
import type { Codec, Full, Level } from "./index.ts";
import { summarize } from "./summarize.ts";

const none: Codec = { hardware: false, software: false };
const hardware: Codec = { hardware: true, software: false };
const software: Codec = { hardware: false, software: true };
const undetectable: Codec = { hardware: undefined, software: true };

function report(h264: Codec, vp8: Codec, rest: Codec = none): Full {
	return {
		webtransport: "full",
		audio: { capture: true, encoding: { aac: "full", opus: "full" } },
		video: { capture: "full", encoding: { h264, vp8, h265: rest, vp9: rest, av1: rest } },
	};
}

const cases: [name: string, support: Full, expected: Level][] = [
	["hardware", report(hardware, hardware), "full"],
	["software only", report(software, software), "partial"],
	["undetectable hardware", report(undetectable, undetectable), "full"],
	["hardware and software", report(hardware, software), "full"],
	["undetectable and software", report(undetectable, software), "full"],
	// An unusable codec says nothing about how the usable ones encode.
	["software with unusable undetectable codecs", report(software, software, { software: false }), "partial"],
	["no usable codecs", report(none, none), "none"],
	["no usable codecs, undetectable hardware", report({ software: false }, none), "none"],
];

for (const [name, support, expected] of cases) {
	test(`summarizes ${name} as ${expected}`, () => {
		expect(summarize(support)).toBe(expected);
	});
}

test("still warns about fallback capture when hardware is undetectable", () => {
	const support = report(undetectable, undetectable);
	support.video.capture = "partial";
	expect(summarize(support)).toBe("partial");
});
