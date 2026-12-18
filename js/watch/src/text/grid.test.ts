import { afterAll, beforeAll, expect, test } from "bun:test";
import type { Caption } from "./cea608/index.ts";
import * as Grid from "./grid.ts";

// Just enough of the DOM for the grid, refusing any markup assignment.
class Node {
	readonly tag: string;
	readonly style: Record<string, string> = {};
	children: Node[] = [];
	textContent = "";
	constructor(tag: string) {
		this.tag = tag;
	}
	appendChild(child: Node) {
		this.children.push(child);
	}
	replaceChildren(...children: Node[]) {
		this.children = children;
	}
	set innerHTML(_: string) {
		throw new Error("innerHTML is never used for captions");
	}
}

// Every node the stub document made, so a test reads back what the grid built.
const created: Node[] = [];
const saved = Object.getOwnPropertyDescriptor(globalThis, "document");
beforeAll(() => {
	Object.defineProperty(globalThis, "document", {
		configurable: true,
		value: {
			createElement: (tag: string) => {
				const node = new Node(tag);
				created.push(node);
				return node;
			},
		},
	});
});
afterAll(() => {
	if (saved) Object.defineProperty(globalThis, "document", saved);
	else Reflect.deleteProperty(globalThis, "document");
});

test("lays rows out on the 608 grid and writes the text as text", () => {
	created.length = 0;
	const element = Grid.create();
	const [grid] = created;
	expect(grid.style.gridTemplateRows).toBe("repeat(15, 1fr)");

	const caption: Caption = {
		rows: [
			{
				row: 14,
				indent: 4,
				spans: [
					{ text: "<img src=x onerror=alert(1)>", color: "yellow", italic: false, underline: false },
					{ text: " &amp;", color: "white", italic: true, underline: true },
				],
			},
		],
	};
	Grid.fill(element, caption);

	const [row] = grid.children;
	expect(grid.children.length).toBe(1);
	expect(row.style.gridRow).toBe("14");
	// Indented by glyph advances, inside the centered 32 columns.
	expect(row.style.marginLeft).toBe("calc((100cqw - 32ch) / 2 + 4ch)");
	// Sized so 32 glyphs fit the grid's width as well as a row's height.
	expect(row.style.fontSize).toMatch(/^min\([\d.]+cqh, [\d.]+cqw\)$/);
	expect(row.children.map((span) => span.textContent)).toEqual(["<img src=x onerror=alert(1)>", " &amp;"]);
	expect(row.children[0].style.color).toBe("#ff0");
	expect(row.children[1].style.fontStyle).toBe("italic");
	expect(row.children[1].style.textDecoration).toBe("underline");

	Grid.fill(element, { rows: [] });
	expect(grid.children).toEqual([]);
});
