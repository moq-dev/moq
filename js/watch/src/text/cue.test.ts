import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { bound, MAX_SPANS, MAX_TEXT, render, type Span } from "./cue.ts";

// Just enough of the DOM for the span builder. Every path that parses markup or writes a raw
// attribute string throws, so a test passing proves the builder never takes one.
class Style {
	[key: string]: string;
}
class Element {
	readonly tag: string;
	readonly style = new Style();
	readonly attributes: Record<string, string> = {};
	children: (Element | string)[] = [];
	title = "";
	lang = "";
	constructor(tag: string) {
		this.tag = tag;
	}
	append(...nodes: (Element | string)[]) {
		this.children.push(...nodes);
	}
	setAttribute(name: string, value: string) {
		if (name === "style" || name.startsWith("on")) throw new Error(`raw ${name} attribute written`);
		this.attributes[name] = value;
	}
	set innerHTML(_: string) {
		throw new Error("innerHTML is never used for captions");
	}
	set outerHTML(_: string) {
		throw new Error("outerHTML is never used for captions");
	}
	insertAdjacentHTML() {
		throw new Error("insertAdjacentHTML is never used for captions");
	}
}

const saved = Object.getOwnPropertyDescriptor(globalThis, "document");
beforeAll(() => {
	Object.defineProperty(globalThis, "document", {
		configurable: true,
		value: { createElement: (tag: string) => new Element(tag) },
	});
});
afterAll(() => {
	if (saved) Object.defineProperty(globalThis, "document", saved);
	else Reflect.deleteProperty(globalThis, "document");
});

// The tree as tags and text, so a test reads the DOM it would get.
function fake(node: unknown): Element {
	if (!(node instanceof Element)) throw new Error("render built a node outside the fake DOM");
	return node;
}
function shape(node: unknown): unknown {
	if (typeof node === "string") return node;
	const el = fake(node);
	return { [el.tag]: el.children.map(shape) };
}
const build = (spans: Span[]) => render(spans).map(shape);
const only = (span: Span) => fake(render([span])[0]);

describe("render", () => {
	test("a plain span is a text node", () => {
		expect(build([{ text: "hello" }, { text: "\n" }, { text: "world" }])).toEqual(["hello", "\n", "world"]);
	});

	test("bold, italic and underline nest as b > i > u", () => {
		expect(build([{ text: "x", bold: true, italic: true, underline: true }])).toEqual([
			{ b: [{ i: [{ u: ["x"] }] }] },
		]);
	});

	test("ruby puts its annotation in rt", () => {
		expect(build([{ text: "漢", ruby: "kan" }])).toEqual([{ ruby: ["漢", { rt: ["kan"] }] }]);
	});

	test("voice and lang become properties of a span", () => {
		const el = only({ text: "hi", voice: "Marta", lang: "en-GB" });
		expect(el.tag).toBe("span");
		expect(el.title).toBe("Marta");
		expect(el.lang).toBe("en-GB");
		expect(el.attributes).toEqual({ part: "voice" });
	});

	test("colors, size and family are style properties", () => {
		const el = only({ text: "x", color: "yellow", backgroundColor: "#000", fontSize: 10, fontFamily: "monospace" });
		expect({ ...el.style }).toEqual({
			color: "yellow",
			backgroundColor: "#000",
			fontFamily: "monospace",
			fontSize: "calc(var(--overlay-height) * 10 / 100)",
		});
	});

	test("the default family and a non-finite size set nothing", () => {
		expect(build([{ text: "x", fontFamily: "default", fontSize: Number.NaN }])).toEqual(["x"]);
	});

	// The page's only exposure to publisher strings: each must land as text or a style property.
	describe("hostile values stay inert", () => {
		const hostile = [
			"<img src=x onerror=alert(1)>",
			"&lt;img src=x onerror=alert(1)&gt;",
			'"><script>alert(1)</script>',
			"red;background:url(javascript:alert(1))",
		];

		test.each(hostile)("as text: %s", (value) => {
			expect(build([{ text: value }])).toEqual([value]);
			expect(build([{ text: "x", ruby: value }])).toEqual([{ ruby: ["x", { rt: [value] }] }]);
		});

		test.each(hostile)("as a style or attribute value: %s", (value) => {
			const el = only({ text: "x", color: value, backgroundColor: value, voice: value, lang: value });
			expect(el.style.color).toBe(value);
			expect(el.style.backgroundColor).toBe(value);
			expect(el.title).toBe(value);
			expect(el.lang).toBe(value);
			expect(el.children).toEqual(["x"]);
		});

		// The family is looked up, never passed through, so an unknown name sets nothing.
		test("an unknown font family sets nothing", () => {
			expect(build([{ text: "x", fontFamily: "x; color: red" as Span["fontFamily"] }])).toEqual(["x"]);
		});
	});
});

describe("bound", () => {
	test("keeps a small cue whole", () => {
		const spans = [{ text: "a" }, { text: "b", ruby: "c" }];
		expect(bound(spans)).toEqual(spans);
	});

	test("caps the span count", () => {
		const spans = Array.from({ length: MAX_SPANS * 4 }, () => ({ text: "x" }));
		expect(bound(spans)).toHaveLength(MAX_SPANS);
	});

	test("caps the total text, ruby included", () => {
		const big = "x".repeat(MAX_TEXT);
		const kept = bound([{ text: "ab", ruby: "cd" }, { text: big }, { text: "lost" }]);
		expect(kept.map((s) => s.text.length + (s.ruby?.length ?? 0)).reduce((a, b) => a + b)).toBe(MAX_TEXT);
		expect(kept).toHaveLength(2);
	});

	test("drops a ruby annotation cut to nothing", () => {
		const kept = bound([{ text: "x".repeat(MAX_TEXT), ruby: "lost" }, { text: "y" }]);
		expect(kept).toHaveLength(1);
		expect("ruby" in kept[0]).toBe(false);
		expect("ruby" in bound([{ text: "a" }])[0]).toBe(false);
	});
});
