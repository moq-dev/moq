import { describe, expect, it } from "bun:test";
import { renderVTTCueString } from "media-captions";
import * as Xml from "./ttml/xml.ts";
import { decode, document, MAX_CUES, MAX_LENGTH, MAX_REGIONS, MAX_RUNS, MAX_STYLE_VALUE, MAX_TEXT } from "./ttml.ts";

// A document in the TTML namespaces, with `body` holding `content` and `head` holding `head`.
function tt(content: string, head = "", attrs = ""): string {
	return `<?xml version="1.0" encoding="UTF-8"?>
<tt xmlns="http://www.w3.org/ns/ttml" xmlns:tts="http://www.w3.org/ns/ttml#styling"
    xmlns:ttp="http://www.w3.org/ns/ttml#parameter" xml:lang="en" ${attrs}>
  <head>${head}</head>
  <body>${content}</body>
</tt>`;
}

const cues = (text: string) => document(text).cues;

// Each cue as its interval in seconds and its text, for terse assertions.
function texts(text: string) {
	return cues(text).map((cue) => ({ start: cue.startTime, end: cue.endTime, text: cue.text }));
}

describe("timing", () => {
	it("times a paragraph by clock and offset expressions on the media clock", () => {
		const doc = tt(`<div>
			<p begin="00:01:02.500" end="00:01:04.000">One</p>
			<p begin="70s" dur="1500ms">Two</p>
		</div>`);
		expect(texts(doc)).toEqual([
			{ start: 62.5, end: 64, text: "One" },
			{ start: 70, end: 71.5, text: "Two" },
		]);
	});

	it("times children from their parent's begin and clips them to its end", () => {
		const doc = tt(`<div begin="10s" end="14s"><p begin="1s" end="9s">Clipped</p></div>`);
		expect(texts(doc)).toEqual([{ start: 11, end: 14, text: "Clipped" }]);
	});

	it("reads frames and ticks under the document's rates", () => {
		const doc = tt(`<p begin="00:00:01:12" end="50t">Rates</p>`, "", 'ttp:frameRate="24" ttp:tickRate="10"');
		expect(texts(doc)).toEqual([{ start: 1.5, end: 5, text: "Rates" }]);
	});

	it("defaults ttp:tickRate to the effective frame rate", () => {
		const doc = tt(
			`<p begin="0s" end="30000t">Ticks</p>`,
			"",
			'ttp:frameRate="30" ttp:frameRateMultiplier="1000 1001"',
		);
		expect(texts(doc)[0].end).toBeCloseTo(1001, 6);
	});

	it("cuts a paragraph where a timed span starts and ends", () => {
		const doc = tt(`<p begin="0s" end="4s">Hello <span begin="2s">world</span></p>`);
		expect(texts(doc)).toEqual([
			{ start: 0, end: 2, text: "Hello" },
			{ start: 2, end: 4, text: "Hello world" },
		]);
	});

	it("reports no span for a document whose body never shows", () => {
		const empty = document(`<tt xmlns="http://www.w3.org/ns/ttml"><head/></tt>`);
		expect(empty.start).toBeUndefined();
		expect(empty.end).toBeUndefined();
	});

	it("reports the span its body covers", () => {
		const open = document(tt(`<p>x</p>`));
		expect(open.start?.asSecs()).toBe(0);
		expect(open.end).toBeUndefined();
		// A cue with no end anywhere shows for a bounded time.
		expect(open.cues[0].endTime).toBe(30);
		const text = `<tt xmlns="http://www.w3.org/ns/ttml"><body begin="00:00:03" end="00:00:04"><p>x</p></body></tt>`;
		const clipped = document(text);
		expect([clipped.start?.asSecs(), clipped.end?.asSecs()]).toEqual([3, 4]);
	});

	it("drops content that never shows", () => {
		const doc = tt(`<p begin="5s" end="5s">Empty interval</p><p begin="1s" end="2s">  </p>`);
		expect(texts(doc)).toEqual([]);
	});
});

describe("text", () => {
	it("collapses a space run that spans merged or styled space-only spans", () => {
		expect(texts(tt(`<p begin="0s" end="1s">Hello <span> world</span></p>`))[0].text).toBe("Hello world");
		expect(texts(tt(`<p begin="0s" end="1s">A <span tts:fontWeight="bold"> </span> B</p>`))[0].text).toBe("A B");
		expect(texts(tt(`<p begin="0s" end="1s">A <span tts:fontWeight="bold"> </span><br/>B</p>`))[0].text).toBe(
			"A\nB",
		);
	});

	it("collapses whitespace, breaks lines on br, and keeps markup in text as text", () => {
		const [cue] = cues(
			tt(`<p begin="0s" end="1s">
			first   line<br/>  &lt;img src=x onerror=alert(1)&gt; &amp; "more"
		</p>`),
		);
		// What media-captions assigns to innerHTML: every character of the text escaped, no element.
		expect(renderVTTCueString(cue)).toBe("first line\n&lt;img src=x onerror=alert(1)&gt; &amp; &quot;more&quot;");
	});

	it("keeps the line breaks of hidden content, since tts:visibility hides glyphs, not layout", () => {
		expect(texts(tt(`<p begin="0s" end="1s">A<span tts:visibility="hidden">B<br/></span>C</p>`))[0].text).toBe(
			"A\nC",
		);
	});

	it("keeps a span's xml:space preserve inside a paragraph that collapses", () => {
		const doc = tt(`<p begin="0s" end="1s">a<span xml:space="preserve">  b  </span>c</p>`);
		expect(texts(doc)[0].text).toBe("a  b  c");
	});

	it("trims the space before a line break", () => {
		expect(texts(tt(`<p begin="0s" end="1s" tts:color="yellow">Hello <br/>world</p>`))[0].text).toBe(
			"Hello\nworld",
		);
	});

	it("keeps edge and line-break spaces under xml:space preserve", () => {
		const doc = tt(`<p begin="0s" end="1s" xml:space="preserve"> a<br/> b </p>`);
		expect(texts(doc)[0].text).toBe(" a\n b ");
	});

	it("draws no text an author hides with tts:display or tts:visibility", () => {
		expect(texts(tt(`<p begin="0s" end="1s" tts:display="none">gone</p>`))).toEqual([]);
		expect(texts(tt(`<p begin="0s" end="1s">a <span tts:visibility="hidden">b</span></p>`))[0].text).toBe("a");
		const shown = tt(
			`<p begin="0s" end="1s" tts:visibility="hidden">hidden <span tts:visibility="visible">shown</span></p>`,
		);
		expect(texts(shown)[0].text).toBe("shown");
	});

	it("ignores elements outside the TTML namespace, including during region selection", () => {
		const doc = tt(
			`<p begin="0s" end="1s">kept<x:image xmlns:x="urn:example" region="missing">dropped</x:image></p>`,
		);
		expect(texts(doc)[0].text).toBe("kept");
	});

	it("cuts a cue's text and runs to their bounds", () => {
		const [long] = cues(tt(`<p begin="0s" end="1s">${"x".repeat(MAX_TEXT + 10)}</p>`));
		expect(long.text).toHaveLength(MAX_TEXT);
		const alternating = Array.from({ length: MAX_RUNS + 10 }, (_, i) =>
			i % 2 ? `<span tts:fontWeight="bold">b</span>` : "a",
		).join("");
		const [many] = cues(tt(`<p begin="0s" end="1s">${alternating}</p>`));
		expect(many.text.match(/<b>/g)).toHaveLength(MAX_RUNS / 2);
	});
});

describe("styles", () => {
	const head = `<styling>
		<style xml:id="base" tts:color="yellow" tts:fontWeight="bold"/>
		<style xml:id="boxed" style="base" tts:backgroundColor="#000000c0"/>
	</styling>
	<layout>
		<region xml:id="top" tts:origin="10% 5%" tts:extent="80% 20%" tts:displayAlign="before" tts:textAlign="left"/>
	</layout>`;

	it("resolves referenced, chained, and inline styles, and region inheritance", () => {
		const [cue] = cues(
			tt(
				`<div region="top"><p begin="0s" end="1s" style="boxed">A <span tts:fontStyle="italic" tts:color="red">b</span></p></div>`,
				head,
			),
		);
		expect(cue.region).toMatchObject({
			width: 80,
			lines: MAX_CUES,
			regionAnchorX: 0,
			regionAnchorY: 0,
			viewportAnchorX: 10,
			viewportAnchorY: 5,
		});
		expect(cue.align).toBe("left");
		// The shared background goes on the cue box; the colors differ, so each is a CSP-safe color class.
		expect(cue.style).toEqual({ "--cue-bg-color": "#000000c0" });
		expect(cue.text).toBe("<c.moq-c-yellow><b>A </b></c><c.moq-c-red><b><i>b</i></b></c>");
		expect(renderVTTCueString(cue)).toBe(
			'<span class="moq-c-yellow"><b>A </b></span><span class="moq-c-red"><b><i>b</i></b></span>',
		);
	});

	it("draws a style every run shares on the cue box, in any CSS color, including across br breaks", () => {
		const [cue] = cues(
			tt(`<p begin="0s" end="1s" tts:color="#123456" tts:fontFamily="serif">a <span>b</span></p>`),
		);
		expect(cue.style).toEqual({ "--cue-color": "#123456", "font-family": "serif" });
		expect(cue.text).toBe("a b");

		const style = `<styling><style xml:id="s" tts:fontSize="80%" tts:backgroundColor="#000000c2" tts:color="#ffcc00"/></styling>`;
		const [multiline] = cues(
			tt(`<p begin="0s" end="1s"><span style="s">Line one</span><br/><span style="s">Line two</span></p>`, style),
		);
		expect(multiline.style).toEqual({
			"--cue-color": "#ffcc00",
			"--cue-bg-color": "#000000c2",
			"font-size": "calc(var(--overlay-height) * 4 / 100)",
			"--cue-line-height": "1.2em",
		});
		expect(multiline.text).toBe("Line one\nLine two");
	});

	it("drops a differing color that no WebVTT color class draws", () => {
		const [cue] = cues(tt(`<p begin="0s" end="1s">a <span tts:color="#123456">b</span></p>`));
		expect(cue.style).toBeUndefined();
		expect(cue.text).toBe("a b");
	});

	it("finds the WebVTT color class for every opaque spelling of a color", () => {
		for (const red of ["red", "#FF0000", "#ff0000ff", "rgb(255,0,0)", "rgba(255,0,0,255)"]) {
			const [cue] = cues(tt(`<p begin="0s" end="1s">a<span tts:color="${red}">b</span></p>`));
			expect(cue.text).toBe("a<c.moq-c-red>b</c>");
		}
		// A translucent color is not the class's color.
		const [translucent] = cues(tt(`<p begin="0s" end="1s">a<span tts:color="#ff000080">b</span></p>`));
		expect(translucent.text).toBe("ab");
	});

	it("treats a style set on only some runs as differing within the cue", () => {
		const [cue] = cues(tt(`<p begin="0s" end="1s">a <span tts:color="red" tts:fontFamily="serif">b</span></p>`));
		// Neither the color nor the family is on every run, so neither goes on the cue box.
		expect(cue.style).toBeUndefined();
		expect(cue.text).toBe("a <c.moq-c-red>b</c>");
	});

	it("anchors a region by the edge its display alignment grows from", () => {
		const layout = `<layout>
			<region xml:id="after" tts:origin="3% 0%" tts:extent="97% 97%" tts:displayAlign="after"/>
			<region xml:id="center" tts:origin="10% 20%" tts:extent="80% 40%" tts:displayAlign="center"/>
		</layout>`;
		const [after, center] = cues(
			tt(`<p begin="0s" end="1s" region="after">a</p><p begin="0s" end="1s" region="center">c</p>`, layout),
		);
		expect(after.region).toMatchObject({ regionAnchorY: 100, viewportAnchorX: 3, viewportAnchorY: 97 });
		expect(center.region).toMatchObject({ regionAnchorY: 50, viewportAnchorX: 10, viewportAnchorY: 40 });
	});

	it("resolves a region's cell coordinates on their respective axes", () => {
		const layout = `<layout><region xml:id="r" tts:origin="4c 12c" tts:extent="24c 2c"/></layout>`;
		const [cue] = cues(tt(`<p begin="0s" end="1s" region="r">x</p>`, layout, 'ttp:cellResolution="32 15"'));
		expect(cue.region).toMatchObject({ width: 75, viewportAnchorX: 12.5, viewportAnchorY: 80 });
	});

	it("places vertical cues in their authored region", () => {
		const layout = `<layout><region xml:id="r" tts:origin="85% 10%" tts:extent="10% 80%" tts:writingMode="tbrl"/></layout>`;
		const [cue] = cues(tt(`<p begin="0s" end="1s" region="r">x</p>`, layout));
		expect(cue.vertical).toBe("rl");
		expect(cue.region).toBeNull();
		expect(cue.style).toMatchObject({ left: "85%", top: "10%", width: "10%", height: "80%" });
	});

	it("merges simultaneous vertical paragraphs into separate columns", () => {
		const layout = `<layout><region xml:id="r" tts:origin="85% 10%" tts:extent="10% 80%" tts:writingMode="tbrl"/></layout>`;
		const [cue] = cues(
			tt(`<p begin="0s" end="1s" region="r">one</p><p begin="0s" end="1s" region="r">two</p>`, layout),
		);
		expect(
			cues(tt(`<p begin="0s" end="1s" region="r">one</p><p begin="0s" end="1s" region="r">two</p>`, layout)),
		).toHaveLength(1);
		expect(cue.text).toBe("one\ntwo");
	});

	it("maps vertical display alignment onto its horizontal block axis", () => {
		const region = (align: string) =>
			`<layout><region xml:id="r" tts:origin="85% 10%" tts:extent="10% 80%" tts:writingMode="tbrl"${align}/></layout>`;
		const [before] = cues(tt(`<p begin="0s" end="1s" region="r">x</p>`, region("")));
		const [after] = cues(tt(`<p begin="0s" end="1s" region="r">x</p>`, region(' tts:displayAlign="after"')));
		expect(before.style).toMatchObject({ "justify-content": "flex-start", "align-items": "flex-start" });
		expect(after.style).toMatchObject({ "justify-content": "flex-end", "align-items": "flex-start" });
	});

	it("scales an ancestor's relative size from the paragraph's region", () => {
		const layout = `<layout><region xml:id="r" tts:fontSize="10rh"/></layout>`;
		const [cue] = cues(tt(`<div tts:fontSize="100%"><p begin="0s" end="1s" region="r">x</p></div>`, layout));
		expect(cue.style?.["font-size"]).toBe("calc(var(--overlay-height) * 10 / 100)");
	});

	it("resolves a long style chain once, however many elements reference it", () => {
		const styles = Array.from({ length: 2000 }, (_, i) =>
			i === 0 ? '<style xml:id="s0" tts:color="red"/>' : `<style xml:id="s${i}" style="s${i - 1}"/>`,
		).join("");
		const spans = '<span style="s1999">x</span>'.repeat(2000);
		const text = tt(`<p begin="0s" end="1s">${spans}</p>`, `<styling>${styles}</styling>`);
		// Re-resolving the chain per element took over 10 s here; resolved once, it is far inside this.
		const [cue] = cues(text);
		expect(cue.style).toEqual({ "--cue-color": "#ff0000" });
	}, 1000);

	it("resolves a style chain deeper than any engine's call stack", () => {
		// Built as a tree, past the parser's element cap, so the chain alone is deep enough to overflow
		// a recursive resolver in Bun's JSC as well as in Chromium.
		const TTML = "http://www.w3.org/ns/ttml";
		const node = (name: string, attributes: [string, string][], children: (Xml.Element | string)[] = []) => ({
			name,
			namespace: TTML,
			attributes: new Map(attributes),
			children,
		});
		const id = `{${Xml.XML_NAMESPACE}}id`;
		const depth = 200_000;
		const styles = Array.from({ length: depth }, (_, i) =>
			i === 0
				? node("style", [
						[id, "s0"],
						["{http://www.w3.org/ns/ttml#styling}color", "red"],
					])
				: node("style", [
						[id, `s${i}`],
						["style", `s${i - 1}`],
					]),
		);
		const p = node(
			"p",
			[
				["begin", "0s"],
				["end", "1s"],
			],
			[node("span", [["style", `s${depth - 1}`]], ["x"])],
		);
		const root = node("tt", [], [node("head", [], [node("styling", [], styles)]), node("body", [], [p])]);
		const [cue] = decode(root).cues;
		expect(cue.style).toEqual({ "--cue-color": "#ff0000" });
	});

	it("applies a region's nested style children before its own attributes", () => {
		const layout = `<layout>
			<region xml:id="r" tts:extent="80% 20%"><style tts:origin="10% 80%" tts:extent="80% 15%" tts:displayAlign="after"/></region>
		</layout>`;
		const [cue] = cues(tt(`<p begin="0s" end="1s" region="r">x</p>`, layout));
		expect(cue.region).toMatchObject({ width: 80, regionAnchorY: 100, viewportAnchorX: 10, viewportAnchorY: 100 });
	});

	it("scales a paragraph's percentage font size from the region it takes from a span", () => {
		const layout = `<layout><region xml:id="r" tts:fontSize="10rh"/></layout>`;
		const [cue] = cues(tt(`<p begin="0s" end="1s" tts:fontSize="150%"><span region="r">x</span></p>`, layout));
		expect(cue.style?.["font-size"]).toBe("calc(var(--overlay-height) * 15 / 100)");
		expect(cue.style?.["--cue-line-height"]).toBe("1.2em");
	});

	it("keeps only the styling it reads, however many unknown attributes a chain carries", () => {
		// Each style adds 60 names of its own, so the chain's tip carries 9000 unknown attributes.
		const unknown = (i: number) => Array.from({ length: 60 }, (_, j) => `tts:z${i}_${j}="1"`).join(" ");
		const styles = Array.from({ length: 150 }, (_, i) =>
			i === 0
				? `<style xml:id="s0" tts:color="red" ${unknown(0)}/>`
				: `<style xml:id="s${i}" style="s${i - 1}" ${unknown(i)}/>`,
		).join("");
		const spans = '<span style="s149">x</span>'.repeat(3000);
		const [cue] = cues(tt(`<p begin="0s" end="1s">${spans}</p>`, `<styling>${styles}</styling>`));
		expect(cue.style).toEqual({ "--cue-color": "#ff0000" });
	}, 1000);

	it("ignores a styling value too long to re-parse on every element that uses it", () => {
		// One 200,000-character family list that 2000 spans reference: re-split per span, that is
		// 400 million characters of work.
		const list = `${"x, ".repeat(66_000)}serif`;
		const head = `<styling><style xml:id="s" tts:fontFamily="${list}" tts:color="red"/></styling>`;
		const spans = '<span style="s">x</span>'.repeat(2000);
		const [cue] = cues(tt(`<p begin="0s" end="1s">${spans}</p>`, head));
		expect(cue.style).toEqual({ "--cue-color": "#ff0000" });
		const short = `<styling><style xml:id="s" tts:fontFamily="${"x, ".repeat(MAX_STYLE_VALUE / 4)}serif"/></styling>`;
		expect(cues(tt(`<p begin="0s" end="1s" style="s">x</p>`, short))[0].style).toEqual({ "font-family": "serif" });
	}, 1000);

	it("gives a region the placement a chained style sets", () => {
		const [cue] = cues(
			tt(
				`<p begin="0s" end="1s" region="r">x</p>`,
				`<styling><style xml:id="place" tts:origin="10% 20%" tts:extent="50% 30%"/><style xml:id="chain" style="place"/></styling>
				<layout><region xml:id="r" style="chain"/></layout>`,
			),
		);
		expect(cue.region).toMatchObject({ width: 50, viewportAnchorX: 10, viewportAnchorY: 20 });
	});

	it("lets a nested span's own background win over its parent span's", () => {
		const [cue] = cues(
			tt(
				`<p begin="0s" end="1s"><span tts:backgroundColor="black">a <span tts:backgroundColor="red">b</span></span></p>`,
			),
		);
		expect(cue.text).toBe("<c.moq-c-bg-black>a </c><c.moq-c-bg-red>b</c>");
	});

	it("drops colors TTML does not define instead of passing them to CSS", () => {
		const [cue] = cues(tt(`<p begin="0s" end="1s" tts:color="red; background:url(x)">x</p>`));
		expect(cue.style).toBeUndefined();
		expect(cue.text).toBe("x");
	});

	it("does not present a paragraph without a region when the document declares regions", () => {
		expect(texts(tt(`<p begin="0s" end="1s">unplaced</p>`, head))).toEqual([]);
		expect(texts(tt(`<p begin="0s" end="1s" region="missing">unknown</p>`, head))).toEqual([]);
	});

	it("places a paragraph in the region its span names, as ffmpeg writes it, keyed by geometry only", () => {
		const [cue] = cues(tt(`<div><p begin="0s" end="1s"><span region="top">Caption</span></p></div>`, head));
		expect(cue.region?.id).toBe("r@80,20,10,5,0");
		expect(cue.align).toBe("left");
	});

	it("takes a region's writing mode, and a paragraph's direction", () => {
		const layout = `<layout>
			<region xml:id="rl" tts:origin="0% 0%" tts:extent="100% 100%" tts:writingMode="rltb"/>
			<region xml:id="tb" tts:origin="0% 0%" tts:extent="100% 100%" tts:writingMode="tbrl"/>
		</layout>`;
		const [rtl, vertical, ltr] = cues(
			tt(
				`<p begin="0s" end="1s" region="rl">a</p><p begin="0s" end="1s" region="tb">b</p><p begin="0s" end="1s" region="rl" tts:direction="ltr">c</p>`,
				layout,
			),
		);
		expect(rtl.style).toEqual({ direction: "rtl" });
		expect(vertical.vertical).toBe("rl");
		expect(ltr.style).toEqual({ direction: "ltr", order: "1" });
	});

	it("gives a short region room for every paragraph it shows at once", () => {
		const layout = `<layout><region xml:id="band" tts:origin="0% 85%" tts:extent="100% 10%" tts:displayAlign="after"/></layout>`;
		const both = cues(
			tt(`<div region="band"><p begin="0s" end="1s">one</p><p begin="0s" end="1s">two</p></div>`, layout),
		);
		expect(both).toHaveLength(2);
		// media-captions shows only a region's last `lines` cues, so both must fit.
		expect(both[0].region?.lines).toBeGreaterThanOrEqual(2);
	});

	it("draws nothing in a region that tts:visibility or tts:display hides", () => {
		const layout = `<layout>
			<region xml:id="hidden" tts:visibility="hidden"/>
			<region xml:id="none" tts:display="none"/>
			<region xml:id="shown"/>
		</layout>`;
		const body = (id: string) => `<p begin="0s" end="1s" region="${id}">${id}</p>`;
		expect(texts(tt(body("hidden") + body("none") + body("shown"), layout)).map((c) => c.text)).toEqual(["shown"]);
		// visibility inherits, so content can show itself again; display does not.
		const visible = (id: string) => `<p begin="0s" end="1s" region="${id}" tts:visibility="visible">${id}</p>`;
		expect(texts(tt(visible("hidden") + visible("none"), layout)).map((c) => c.text)).toEqual(["hidden"]);
	});

	it("shares one region object among the cues of a document", () => {
		const [a, b] = cues(
			tt(`<div region="top"><p begin="0s" end="1s">a</p><p begin="1s" end="2s">b</p></div>`, head),
		);
		expect(a.region).toBe(b.region);
	});

	it("scales percentage and em font sizes from the parent size and ignores unsupported font-size units", () => {
		const [pct] = cues(tt(`<p begin="0s" end="1s" tts:fontSize="100%">x</p>`));
		expect(pct.style?.["font-size"]).toBe("calc(var(--overlay-height) * 5 / 100)");
		const [em] = cues(tt(`<p begin="0s" end="1s" tts:fontSize="0.8em">x</p>`));
		expect(em.style?.["font-size"]).toBe("calc(var(--overlay-height) * 4 / 100)");
		const [unsupported] = cues(tt(`<p begin="0s" end="1s" tts:fontSize="12pt">x</p>`));
		expect(unsupported.style).toBeUndefined();
		expect(unsupported.text).toBe("x");
	});

	it("sizes fonts in cells, keeps explicit zero size, and drops a size that differs within a cue", () => {
		const [shared] = cues(tt(`<p begin="0s" end="1s" tts:fontSize="2c">a</p>`, "", 'ttp:cellResolution="32 10"'));
		expect(shared.style?.["font-size"]).toBe("calc(var(--overlay-height) * 20 / 100)");
		const [zero] = cues(tt(`<p begin="0s" end="1s" tts:fontSize="0c">hidden</p>`));
		expect(zero.style?.["font-size"]).toBe("calc(var(--overlay-height) * 0 / 100)");
		const [mixed] = cues(tt(`<p begin="0s" end="1s">a<span tts:fontSize="50%">b</span></p>`));
		expect(mixed.style).toBeUndefined();
	});

	it("leaves a cue of a document without regions to the renderer's default placement", () => {
		expect(cues(tt(`<p begin="0s" end="1s">x</p>`))[0].region).toBeNull();
	});

	it("places pixel lengths against the root extent", () => {
		const [cue] = cues(
			tt(
				`<p begin="0s" end="1s" region="r">x</p>`,
				`<layout><region xml:id="r" tts:origin="192px 108px" tts:extent="960px 540px"/></layout>`,
				'tts:extent="1920px 1080px"',
			),
		);
		expect(cue.region).toMatchObject({ width: 50, viewportAnchorX: 10, viewportAnchorY: 10 });
	});

	it("maps rw and rh by their unit, whichever coordinate they appear in", () => {
		const [cue] = cues(
			tt(
				`<p begin="0s" end="1s" region="r">x</p>`,
				`<layout><region xml:id="r" tts:origin="10rh 20rw" tts:extent="50rw 30rh"/></layout>`,
				'tts:extent="1920px 1080px"',
			),
		);
		// 10rh is 108 px across 1920, 20rw is 384 px down 1080.
		expect(cue.region?.viewportAnchorX).toBeCloseTo(5.625, 6);
		expect(cue.region?.viewportAnchorY).toBeCloseTo(35.556, 3);
		// Without a root extent there is no aspect ratio to cross the axes with.
		expect(() =>
			cues(
				tt(
					`<p begin="0s" end="1s" region="r">x</p>`,
					`<layout><region xml:id="r" tts:origin="10rh 20rw"/></layout>`,
				),
			),
		).toThrow(/root tts:extent/);
	});
});

describe("refusals", () => {
	const refuses = (text: string, message: RegExp) => expect(() => document(text)).toThrow(message);

	it("refuses another root, time base, or time container", () => {
		refuses(`<tt><body/></tt>`, /root/);
		refuses(tt(`<p>x</p>`, "", 'ttp:timeBase="smpte"'), /time base/);
		refuses(tt(`<div timeContainer="seq"><p>x</p></div>`), /seq/);
	});

	it("refuses unsupported time expressions and lengths", () => {
		refuses(tt(`<p begin="1.5.2s">x</p>`), /time expression/);
		refuses(tt(`<p region="r">x</p>`, `<layout><region xml:id="r" tts:origin="1em 1em"/></layout>`), /length/);
	});

	it("refuses a style cycle", () => {
		const head = `<styling><style xml:id="a" style="b"/><style xml:id="b" style="a"/></styling>`;
		refuses(tt(`<p begin="0s" end="1s" style="a">x</p>`, head), /cycle/);
	});

	it("refuses malformed XML, a DOCTYPE, and an unknown entity", () => {
		refuses(tt(`<p begin="0s" end="1s">open`), /well-formed/);
		refuses(`<!DOCTYPE tt [<!ENTITY x "y">]><tt xmlns="http://www.w3.org/ns/ttml"/>`, /DOCTYPE/);
		refuses(tt(`<p begin="0s" end="1s">&x;</p>`), /well-formed/);
		refuses(tt(`<p begin="0s" end="1s">&constructor;</p>`), /well-formed/);
	});

	it("refuses a document presenting more than four regions at once (IMSC 1.1 §7.12.1.3)", () => {
		const ids = Array.from({ length: MAX_REGIONS + 1 }, (_, i) => `r${i}`);
		const layout = `<layout>${ids.map((id) => `<region xml:id="${id}" tts:origin="0% 0%" tts:extent="10% 10%"/>`).join("")}</layout>`;
		const body = (n: number) =>
			ids
				.slice(0, n)
				.map((id) => `<p begin="0s" end="1s" region="${id}">x</p>`)
				.join("");
		expect(cues(tt(body(MAX_REGIONS), layout))).toHaveLength(MAX_REGIONS);
		refuses(tt(body(MAX_REGIONS + 1), layout), /regions/);
	});

	it("counts the regions presented at one time, not over the whole document", () => {
		const ids = Array.from({ length: MAX_REGIONS + 1 }, (_, i) => `r${i}`);
		const layout = `<layout>${ids.map((id) => `<region xml:id="${id}" tts:origin="0% 0%" tts:extent="10% 10%"/>`).join("")}</layout>`;
		const body = ids.map((id, i) => `<p begin="${i}s" end="${i + 1}s" region="${id}">x</p>`).join("");
		expect(cues(tt(body, layout))).toHaveLength(MAX_REGIONS + 1);
	});

	it("allows exactly twice the cue cap of intervals in a paragraph", () => {
		const blanks = (n: number) =>
			Array.from({ length: n }, (_, i) => `<span begin="${i}s" end="${i + 1}s"> </span>`).join("");
		expect(cues(tt(`<p begin="0s" end="${2 * MAX_CUES}s">${blanks(2 * MAX_CUES)}</p>`))).toEqual([]);
		refuses(tt(`<p begin="0s" end="${2 * MAX_CUES + 1}s">${blanks(2 * MAX_CUES + 1)}</p>`), /intervals/);
	});

	it("refuses a timed paragraph whose interval-by-segment work exceeds the bound", () => {
		const timed = Array.from(
			{ length: 2 * MAX_CUES },
			(_, i) => `<span begin="${i}s" end="${i + 1}s"> </span>`,
		).join("");
		const extra = "<span> </span>".repeat(100);
		refuses(tt(`<p begin="0s" end="${2 * MAX_CUES}s">${timed}${extra}</p>`), /interval segment steps/);
	});

	it("refuses a document over its length, element, depth, or cue bounds", () => {
		refuses(" ".repeat(MAX_LENGTH + 1), /characters/);
		refuses(tt("<br/>".repeat(5000)), /too many elements/);
		refuses(tt(`${"<div>".repeat(80)}${"</div>".repeat(80)}`), /too deeply/);
		const many = Array.from({ length: MAX_CUES + 1 }, (_, i) => `<p begin="${i}s" end="${i + 1}s">c</p>`);
		refuses(tt(many.join("")), /cues/);
	});
});
