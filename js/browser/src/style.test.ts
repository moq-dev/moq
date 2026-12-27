import { expect, test } from "bun:test";
import { stylesheet } from "./style.ts";

test("constructs one stylesheet per document and CSS text", () => {
	const created: FakeSheet[] = [];
	class FakeSheet {
		constructor() {
			created.push(this);
		}

		replaceSync(_css: string): void {}
	}
	const makeWindow = (): Window => {
		const window = Object.create(globalThis) as Window;
		Object.defineProperty(window, "CSSStyleSheet", { value: FakeSheet });
		return window;
	};
	const window = makeWindow();
	const firstDocument = { defaultView: window } as Document;
	const secondDocument = { defaultView: window } as Document;

	const first = stylesheet(firstDocument, "a{}");
	expect(stylesheet(firstDocument, "a{}")).toBe(first);
	expect(stylesheet(firstDocument, "b{}")).not.toBe(first);
	expect(stylesheet(secondDocument, "a{}")).not.toBe(first);
	expect(created).toHaveLength(3);
});

test("does not construct a stylesheet for a frameless document", () => {
	expect(stylesheet({ defaultView: null } as Document, "a{}")).toBeUndefined();
});
