import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";
import type MoqWatch from "../../element";

test("leaves the presets inert inside a <moq-sync>, whose own delay applies instead", async () => {
	// The only DOM the tab touches: elements that record their listeners, classes, and text.
	type Stub = Record<string, unknown> & { listeners: Map<string, (event: unknown) => void>; classes: Set<string> };
	const created: Stub[] = [];
	const element = (): Stub => {
		const attributes = new Map<string, string>();
		const listeners = new Map<string, (event: unknown) => void>();
		const classes = new Set<string>();
		const stub: Stub = {
			listeners,
			classes,
			style: {},
			dataset: {},
			textContent: "",
			classList: {
				add: (...names: string[]) => {
					for (const name of names) classes.add(name);
				},
				remove: (name: string) => classes.delete(name),
				toggle: (name: string, force: boolean) => (force ? classes.add(name) : classes.delete(name)),
			},
			setAttribute: (name: string, value: string) => attributes.set(name, value),
			removeAttribute: (name: string) => attributes.delete(name),
			getAttribute: (name: string) => attributes.get(name) ?? null,
			append: () => {},
			appendChild: () => {},
			addEventListener: (type: string, listener: (event: unknown) => void) => listeners.set(type, listener),
			removeEventListener: () => {},
		};
		created.push(stub);
		return stub;
	};
	const original = {
		document: globalThis.document,
		frame: globalThis.requestAnimationFrame,
		cancel: globalThis.cancelAnimationFrame,
	};
	globalThis.document = {
		createElement: element,
		createTextNode: (text: string) => ({ text }),
		addEventListener: () => {},
		removeEventListener: () => {},
	} as unknown as Document;
	globalThis.requestAnimationFrame = () => 0;
	globalThis.cancelAnimationFrame = () => {};

	const group = new Signal<object | undefined>({});
	const outOfSync = new Signal(false);
	const delay = new Signal<unknown>("auto");
	const watch = {
		controls: { delay },
		sync: { in: { sync: group }, out: { delay: new Signal(Duration.millis(300)), outOfSync } },
		get delay() {
			return delay.peek();
		},
		set delay(value) {
			delay.set(value);
		},
	} as unknown as MoqWatch;

	// `@moq/ui` defines its own elements as it loads, against stand-ins for the registry.
	const globals = { element: globalThis.HTMLElement, registry: globalThis.customElements };
	globalThis.HTMLElement ??= class {} as unknown as typeof HTMLElement;
	globalThis.customElements ??= { define: () => {}, get: () => undefined } as unknown as CustomElementRegistry;
	const effect = new Effect();
	try {
		const { latencyTab } = await import("./latency");
		latencyTab(effect, watch);
		await Promise.resolve();
		const chips = created.filter((stub) => stub.type === "button");
		const auto = chips[0];
		expect(chips.length).toBe(6);
		expect(chips.every((chip) => chip.disabled === true)).toBe(true);
		expect(auto.classes.has("chip--active")).toBe(false);

		chips[3].listeners.get("click")?.({});
		expect(delay.peek()).toBe("auto");

		// Out of step, the member plays alone at its own delay, which the presets set again.
		outOfSync.set(true);
		for (let i = 0; i < 5; i++) await Promise.resolve();
		expect(chips.every((chip) => chip.disabled === false)).toBe(true);
		chips[2].listeners.get("click")?.({});
		expect(delay.peek()).toEqual(Duration.millis(250));
		outOfSync.set(false);
		delay.set("auto");

		// Out of the group, likewise.
		group.set(undefined);
		for (let i = 0; i < 5; i++) await Promise.resolve();
		expect(chips.every((chip) => chip.disabled === false)).toBe(true);
		expect(auto.classes.has("chip--active")).toBe(true);
		chips[1].listeners.get("click")?.({});
		expect(delay.peek()).toEqual(Duration.millis(100));
	} finally {
		effect.close();
		globalThis.HTMLElement = globals.element;
		globalThis.customElements = globals.registry;
		globalThis.document = original.document;
		globalThis.requestAnimationFrame = original.frame;
		globalThis.cancelAnimationFrame = original.cancel;
	}
});
