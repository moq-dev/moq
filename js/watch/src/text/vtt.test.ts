import { describe, expect, test } from "bun:test";
import type { ParseError } from "media-captions";
import { bound, MAX_SPANS } from "./cue.ts";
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

// One cue's spans, from a payload holding just that cue text.
async function spans(text: string) {
	const [cue] = await decode(`WEBVTT\n\n00:00:00.000 --> 00:00:01.000\n${text}\n`);
	return cue.spans;
}

describe("cue text", () => {
	test("b, i and u style their text", async () => {
		expect(await spans("a <b>bold <i>both</i></b> <u>under</u>")).toEqual([
			{ text: "a " },
			{ text: "bold ", bold: true },
			{ text: "both", bold: true, italic: true },
			{ text: " " },
			{ text: "under", underline: true },
		]);
	});

	test("v names the speaker and lang the language", async () => {
		expect(await spans("<v.loud Marta Kowalczyk>Hello</v> <lang fr>bonjour</lang>")).toEqual([
			{ text: "Hello", voice: "Marta Kowalczyk", classes: ["loud"] },
			{ text: " " },
			{ text: "bonjour", lang: "fr" },
		]);
	});

	test("c keeps its classes and applies the default colors", async () => {
		expect(await spans("<c.yellow.bg_blue.note>hi</c>")).toEqual([
			{ text: "hi", classes: ["yellow", "bg_blue", "note"], color: "yellow", backgroundColor: "blue" },
		]);
	});

	test("ruby annotates its base text", async () => {
		expect(await spans("<ruby>漢<rt>kan</rt>字<rt>ji</rt></ruby>!")).toEqual([
			{ text: "漢", ruby: "kan" },
			{ text: "字", ruby: "ji" },
			{ text: "!" },
		]);
	});

	test("a ruby end tag closes an open rt with it", async () => {
		expect(await spans("<ruby>漢<rt>kan</ruby>!")).toEqual([{ text: "漢", ruby: "kan" }, { text: "!" }]);
	});

	test("entities decode to the characters they name", async () => {
		expect(await spans("Tom &amp; Jerry &lt;3 &#x2665; &bogus; &constructor;")).toEqual([
			{ text: "Tom & Jerry <3 \u2665 &bogus; &constructor;" },
		]);
	});

	test("an inline timestamp is dropped and its text kept", async () => {
		expect(await spans("one <00:00:00.500>two")).toEqual([{ text: "one " }, { text: "two" }]);
	});

	// Anything outside the allowlist is dropped, never built, and the text around it kept.
	test("an unknown or hostile tag is dropped", async () => {
		const shown = (await spans('<img src=x onerror=alert(1)>&lt;script&gt; <font color="red">red</font>'))
			.map((s) => s.text)
			.join("");
		expect(shown).toBe("<script> red");
		const [voiced] = await spans('<v Sneaky" onmouseover="alert(1)>hi</v>');
		expect(voiced).toEqual({ text: "hi", voice: 'Sneaky" onmouseover="alert(1)' });
	});

	test("an unclosed tag and a stray end tag are harmless", async () => {
		expect(await spans("<b>open</i> rest")).toEqual([
			{ text: "open", bold: true },
			{ text: " rest", bold: true },
		]);
		expect(await spans("a < b")).toEqual([{ text: "a < b" }]);
	});

	test("deep nesting stays bounded", async () => {
		const deep = await spans(`${"<c.x>".repeat(10_000)}text`);
		expect(deep).toHaveLength(1);
		expect(deep[0].classes?.length).toBeLessThanOrEqual(16);
	});

	test("an end tag dropped at the depth cap does not close its ancestor", async () => {
		const out = await spans(`${"<c>".repeat(31)}<b><b>x</b>y</b>z`);
		expect(out.map((s) => [s.text, s.bold ?? false])).toEqual([
			["x", true],
			["y", true],
			["z", false],
		]);
	});

	// Each run walks every open tag's classes, so a tag keeps only the first 16. Uncapped, this
	// input costs classes x runs steps and runs past the test timeout.
	test("many classes and many runs stay bounded", async () => {
		const classes = Array.from({ length: 20_000 }, (_, i) => `k${i}`).join(".");
		const out = await spans(`<c.${classes}>${"<z>r".repeat(20_000)}</c>`);
		expect(bound(out)).toHaveLength(MAX_SPANS);
		expect(out.every((s) => s.classes?.length === 16)).toBe(true);
	});

	// Uncapped, each of these runs walks 32 tags of 16 classes and builds a span that bound throws
	// away, so tokenizing stops once the cue cannot keep more.
	test("deep classes and many runs stop at what a cue keeps", async () => {
		const tag = (depth: number) => `<c.${Array.from({ length: 16 }, (_, k) => `d${depth}k${k}`).join(".")}>`;
		const tags = Array.from({ length: 32 }, (_, depth) => tag(depth));
		const out = await spans(`${tags.join("")}${"<z>r".repeat(64_000)}`);
		expect(out.length).toBeLessThanOrEqual(MAX_SPANS + 1);
		expect(bound(out)).toHaveLength(MAX_SPANS);
	});
});
