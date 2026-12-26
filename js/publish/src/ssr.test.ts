import { expect, mock, test } from "bun:test";
import { FakeElement, Registry, stubGlobals } from "@moq/common/test";

// Stand in for the bundler's worklet URLs, as in the element tests.
mock.module("./audio/capture-worklet.ts?worklet", () => ({ default: async () => "blob:capture" }));
mock.module("./video/capture-worker.ts?worklet", () => ({ default: async () => "blob:worker" }));

const entrypoints = [
	["./element.ts", "moq-publish"],
	["./ui/element.ts", "moq-publish-ui"],
	["./support/element.ts", "moq-publish-support"],
] as const;

test("custom-element entrypoints load without browser globals", async () => {
	using globals = stubGlobals({
		HTMLElement: undefined,
		customElements: undefined,
		navigator: undefined,
		document: undefined,
	});
	void globals;
	for (const [path] of entrypoints) await import(`${path}?ssr`);
});

test("re-evaluating an element module keeps the first registration", async () => {
	const registry = new Registry();
	using globals = stubGlobals({ HTMLElement: FakeElement, customElements: registry });
	void globals;
	for (const [path, name] of entrypoints) {
		const first = await import(`${path}?first`);
		const second = await import(`${path}?second`);
		expect(second.default).not.toBe(first.default);
		expect(registry.get(name)).toBe(first.default);
	}
});
