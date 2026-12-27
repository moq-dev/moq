import { beforeAll, describe, expect, test } from "bun:test";
import { VTTCue } from "media-captions";
import { parseVtt, sanitizeVtt } from "./vtt.ts";

describe("sanitizeVtt", () => {
	// Assert on the string the library hands to `innerHTML`, not on the intermediate cue text.
	let render: (cue: VTTCue) => string;

	beforeAll(async () => {
		const url = new URL("../../../../node_modules/media-captions/dist/prod/index.js", import.meta.url);
		const src = await Bun.file(url).text();
		const start = src.indexOf("const DIGIT_RE");
		const end = src.indexOf("function updateTimedVTTCueNodes");
		if (start < 0 || end < 0 || start >= end) {
			throw new Error("media-captions internals moved; update the sanitizer test extraction markers");
		}
		render = new Function(`${src.slice(start, end)}; return renderVTTCueString;`)() as typeof render;
	});

	const html = (text: string) => render(new VTTCue(0, 1, sanitizeVtt(text)));

	// Everything the library may build: allowlisted elements whose only attribute is a prefixed color class.
	const ELEMENT =
		/<\/?(?:b|i|u|ruby|rt|span)>|<(?:b|i|u|ruby|rt|span) class="(?:moq-c-(?:bg-)?(?:white|lime|cyan|red|yellow|magenta|blue|black) ?)+">/g;
	const inert = (text: string) => expect(html(text).replace(ELEMENT, "")).not.toMatch(/[<>"]/);

	test("builds the allowlisted tags", () => {
		expect(html("<b>a</b> <i>b</i> <u>c</u>")).toBe("<b>a</b> <i>b</i> <u>c</u>");
		expect(html("<ruby>漢<rt>kan</rt></ruby>!")).toBe("<ruby>漢<rt>kan</rt></ruby>!");
		expect(html("<ruby>漢<rt>kan</ruby>!")).toBe("<ruby>漢<rt>kan</rt></ruby>!");
		expect(html("<c.yellow.bg_blue>a</c>")).toBe('<span class="moq-c-yellow moq-c-bg-blue">a</span>');
		expect(html("<c.blue.bg_black.red.bg_white>a</c>")).toBe('<span class="moq-c-red moq-c-bg-white">a</span>');
		expect(html("<b.red>a</b>")).toBe('<b class="moq-c-red">a</b>');
	});

	test("drops other tags and classes but keeps the text", () => {
		expect(html("<v Ann>hi <i>you</i></v> <lang en>there</lang>")).toBe("hi <i>you</i> there");
		expect(html("one <00:00:01.000>two <font color=red>three</font>")).toBe("one two three");
		expect(html("<c.loud.lime>a</c>")).toBe('<span class="moq-c-lime">a</span>');
	});

	test("ignores closing tags that match nothing open", () => {
		expect(html("<b>a</i>b</v>c</b>d</b>e")).toBe("<b>abc</b>de");
	});

	// `innerHTML` reads each entity left here as one character of text.
	test("leaves entities for the browser to decode once", () => {
		expect(html("Tom &amp; Jerry")).toBe("Tom &amp; Jerry");
		expect(html("&lt;b&gt; &eacute; &#8217;")).toBe("&lt;b&gt; &eacute; &#8217;");
		expect(html("&amp;lt;")).toBe("&amp;lt;");
		expect(html('5 > 3 "ok"')).toBe("5 &gt; 3 &quot;ok&quot;");
	});

	test("hostile markup builds nothing outside the allowlist", () => {
		for (const text of [
			"<img src=x onerror=alert(1)>",
			"&lt;img src=x onerror=alert(1)&gt;",
			"&amp;lt;img src=x onerror=alert(1)&amp;gt;",
			"<b><script>alert(1)</script></b>",
			"<b onclick=alert(1)>x</b>",
			'<v Eve" onmouseover="alert(1)>x</v>',
			'<c.yellow".red;background:url(//evil)>x</c>',
			"<c.&quot;onclick=alert(1)>x</c>",
			"<<b>img src=x onerror=alert(1)>",
			"<b.__proto__><constructor>x",
			"<b",
		]) {
			inert(text);
		}
	});

	// Every sequence of up to four fragments, so tags, entities and quotes meet in every order.
	test("no combination of fragments escapes the allowlist", () => {
		const parts = [
			"<",
			">",
			"&",
			"amp;",
			"lt;",
			'"',
			"/",
			".",
			"b",
			"c",
			"yellow",
			" ",
			"<rt>",
			"</c>",
			"<img x=y>",
		];
		let texts = [""];
		for (let i = 0; i < 4; i++) {
			texts = texts.flatMap((text) => parts.map((part) => text + part));
			const bad = texts.filter((text) => /[<>"]/.test(html(text).replace(ELEMENT, "")));
			expect(bad).toEqual([]);
		}
	});

	// The library recurses per nested tag, so unbounded nesting would throw out of its render loop.
	test("deep nesting keeps the text", () => {
		expect(html(`${"<b>".repeat(100_000)}deep`)).toContain("deep");
	});
});

describe("parseVtt", () => {
	const times = async (text: string) => (await parseVtt(text)).map((cue) => [cue.startTime, cue.endTime]);

	test("keeps cues timed from the unix epoch, with their settings and region", async () => {
		const [cue, ...rest] = await parseVtt(
			"WEBVTT\n\nREGION\nid:top\nwidth:40%\n\n" +
				"499296:00:01.500 --> 499296:00:03.000 region:top align:left\n<b>hi</b>\n\n" +
				"499296:59:59.000 --> 499297:00:01.000 line:10%\nnext\n",
		);
		const hour = 499296 * 3600;
		expect([cue.startTime, cue.endTime]).toEqual([hour + 1.5, hour + 3]);
		expect(cue.region?.id).toBe("top");
		expect(cue.region?.width).toBe(40);
		expect(cue.align).toBe("left");
		expect(cue.text).toBe("<b>hi</b>");
		expect(rest.map((c) => [c.startTime, c.endTime, c.line])).toEqual([[hour + 3599, hour + 3601, 10]]);
	});

	test("keeps ordinary times, with and without hours", async () => {
		const text =
			"WEBVTT\n\n59:58.000 --> 01:00:01.000\na\n\n01:00:01.000 --> 01:00:02.000\nb\n\n99:59:59.000 --> 100:00:01.000\nc\n";
		expect((await times(text)).slice(0, 2)).toEqual([
			[3598, 3601],
			[3601, 3602],
		]);
		expect(await times("WEBVTT\n\n99:59:59.000 --> 100:00:01.000\nc\n")).toEqual([[359999, 360001]]);
	});

	test("hours too large to represent are dropped", async () => {
		const huge = "9".repeat(400);
		expect(await times(`WEBVTT\n\n${huge}:00:01.000 --> ${huge}:00:02.000\na\n`)).toEqual([]);
	});
});
