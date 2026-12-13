import { describe, expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { CaptionsRenderer, VTTCue } from "media-captions";
import { type Cue, MAX_SPANS, type Region } from "./cue.ts";
import { BUILDERS, builders, fillCue, SpanCue, toVTTCues } from "./layout.ts";

const at = (start: number, end: number) => ({ start: Duration.secs(start), end: Duration.secs(end) });

describe("toVTTCues", () => {
	// The library splices cue text into innerHTML, so it must never see publisher text.
	test("hands the library no text, only spans", () => {
		const [cue] = toVTTCues([{ ...at(1, 2), spans: [{ text: "<img src=x onerror=alert(1)>" }] }]);
		expect(cue.text).toBe("");
		expect(cue.spans).toEqual([{ text: "<img src=x onerror=alert(1)>" }]);
		expect(cue.startTime).toBe(1);
		expect(cue.endTime).toBe(2);
	});

	test("maps every style field and leaves the rest at the library default", () => {
		const [styled, plain] = toVTTCues([
			{
				...at(0, 1),
				spans: [],
				id: "c1",
				style: {
					vertical: "rl",
					line: 20,
					snapToLines: false,
					lineAlign: "end",
					position: 30,
					positionAlign: "line-left",
					size: 40,
					align: "start",
					direction: "rtl",
				},
			},
			{ ...at(0, 1), spans: [] },
		]);
		expect(styled.id).toBe("c1");
		expect([styled.vertical, styled.line, styled.snapToLines, styled.lineAlign]).toEqual(["rl", 20, false, "end"]);
		expect([styled.position, styled.positionAlign, styled.size, styled.align]).toEqual([
			30,
			"line-left",
			40,
			"start",
		]);
		expect(styled.style).toEqual({ direction: "rtl" });
		expect([plain.vertical, plain.line, plain.position, plain.size, plain.align]).toEqual([
			"",
			"auto",
			"auto",
			100,
			"center",
		]);
		expect(plain.style).toBeUndefined();
	});

	// The library pairs a cue with its region element by object identity.
	test("cues sharing a model region share one library region", () => {
		const region: Region = {
			id: "r",
			width: 50,
			lines: 2,
			regionAnchor: [0, 100],
			viewportAnchor: [10, 90],
			scroll: "up",
		};
		const cues: Cue[] = [
			{ ...at(0, 1), spans: [], region },
			{ ...at(1, 2), spans: [], region },
		];
		const [a, b] = toVTTCues(cues);
		expect(a.region).toBe(b.region);
		const r = a.region;
		expect(r && [r.id, r.width, r.lines, r.regionAnchorX, r.regionAnchorY]).toEqual(["r", 50, 2, 0, 100]);
		expect(r && [r.viewportAnchorX, r.viewportAnchorY, r.scroll]).toEqual([10, 90, "up"]);
	});

	test("a region sized only by height gets the lines that fit it", () => {
		const region: Region = { id: "r", width: 80, height: 20, regionAnchor: [0, 0], viewportAnchor: [10, 70] };
		const [cue] = toVTTCues([{ ...at(0, 1), spans: [], region }]);
		expect(cue.region?.lines).toBe(3);
	});

	test("caps the spans it keeps", () => {
		const cue = new SpanCue(
			0,
			1,
			Array.from({ length: 10_000 }, () => ({ text: "x" })),
		);
		expect(cue.spans.length).toBe(MAX_SPANS);
	});
});

describe("fillCue", () => {
	test("empties the element of a cue that carries no spans", () => {
		let children: unknown[] | undefined;
		fillCue({ replaceChildren: (...nodes) => (children = nodes) }, new VTTCue(0, 1, "<b>library html</b>"));
		expect(children).toEqual([]);
	});
});

// Overlay wraps these by name; a library bump that renames them fails here, not on a viewer's page.
describe("builders", () => {
	test("the development build, which tests load, names them", () => {
		expect(builders(CaptionsRenderer.prototype)).toEqual(BUILDERS[0]);
	});

	// Applications bundle the production build, whose private names are shortened.
	test("the production build names them, and they build what Overlay wraps", async () => {
		const url = new URL("../../../../node_modules/media-captions/dist/prod/index.js", import.meta.url);
		const source = await Bun.file(url).text();
		const prod = BUILDERS[1];
		// The class is not importable without a DOM, so read its method bodies from the source.
		const body = (name: string) =>
			source.match(new RegExp(`\\n  ${name}\\((?:cue|region)\\) \\{([\\s\\S]*?)\\n  \\}`))?.[1];
		expect(body(prod.cue)).toContain('setPartAttr(display, "cue-display")');
		expect(body(prod.cue)).toContain("el.innerHTML = renderVTTCueString(cue)");
		expect(body(prod.region)).toContain('setPartAttr(el, "region")');
	});
});
