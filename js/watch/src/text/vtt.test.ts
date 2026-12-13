import { describe, expect, test } from "bun:test";
import type { ParseError } from "media-captions";
import { decode, MAX_LENGTH } from "./vtt.ts";

const secs = (cue: { start: { asSecs(): number }; end: { asSecs(): number } }) => [
	cue.start.asSecs(),
	cue.end.asSecs(),
];

describe("decode", () => {
	test("refuses a segment over the length cap", async () => {
		const long = `WEBVTT\n\n00:00:00.000 --> 00:00:01.000\n${"x".repeat(MAX_LENGTH)}\n`;
		await expect(decode(long)).rejects.toThrow();
	});

	test("keeps timing, id and text", async () => {
		const [cue] = await decode("WEBVTT\n\nintro\n00:00:01.000 --> 00:00:02.500\nHello\nworld\n");
		expect(secs(cue)).toEqual([1, 2.5]);
		expect(cue.id).toBe("intro");
		expect(cue.spans.map((s) => s.text).join("")).toBe("Hello\nworld");
		expect(cue.style).toBeUndefined();
		expect(cue.region).toBeUndefined();
	});

	test("maps every cue setting", async () => {
		const [cue] = await decode(
			"WEBVTT\n\n00:00:00.000 --> 00:00:01.000 vertical:lr line:10%,end position:20%,line-right size:30% align:left\nx\n",
		);
		expect(cue.style).toEqual({
			vertical: "lr",
			line: 10,
			snapToLines: false,
			lineAlign: "end",
			position: 20,
			positionAlign: "line-right",
			size: 30,
			align: "left",
		});
	});

	test("a line number snaps to lines", async () => {
		const [cue] = await decode("WEBVTT\n\n00:00:00.000 --> 00:00:01.000 line:-2\nx\n");
		expect(cue.style).toEqual({ line: -2 });
	});

	test("maps a REGION, shared by the cues that use it", async () => {
		const cues = await decode(
			"WEBVTT\n\nREGION\nid:fred\nwidth:40%\nlines:3\nregionanchor:0%,100%\nviewportanchor:10%,90%\nscroll:up\n\n" +
				"00:00:00.000 --> 00:00:01.000 region:fred\na\n\n00:00:01.000 --> 00:00:02.000 region:fred\nb\n",
		);
		expect(cues[0].region).toEqual({
			id: "fred",
			width: 40,
			lines: 3,
			regionAnchor: [0, 100],
			viewportAnchor: [10, 90],
			scroll: "up",
		});
		expect(cues[1].region).toBe(cues[0].region);
	});

	test("a malformed cue is skipped, the rest kept", async () => {
		const cues = await decode("WEBVTT\n\nnot a timing\nx\n\n00:00:03.000 --> 00:00:04.000\nkept\n");
		expect(cues.map((cue) => cue.spans.map((s) => s.text).join(""))).toEqual(["kept"]);
	});

	test("no cues in an empty segment", async () => {
		expect(await decode("WEBVTT\n")).toEqual([]);
	});

	test("keeps cue times past 99 hours, as moq-mux writes for a source timed from the unix epoch", async () => {
		const cues = await decode(
			"WEBVTT\n\n499296:14:17.500 --> 499296:14:19.000\nfirst\n\n499296:59:59.000 --> 499297:00:01.250 align:left\nsecond\n",
		);
		expect(cues.map(secs)).toEqual([
			[1797466457.5, 1797466459],
			[1797469199, 1797469201.25],
		]);
		expect(cues[1].spans.map((s) => s.text).join("")).toBe("second");
		expect(cues[1].style).toEqual({ align: "left" });
	});

	test("reports why a payload held no cues", async () => {
		const errors: ParseError[] = [];
		expect(await decode("WEBVTT\n\n00:00:01.000 --> later\nx\n", errors)).toEqual([]);
		expect(errors.length).toBeGreaterThan(0);
	});
});
