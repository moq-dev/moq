import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";
import type MoqWatch from "../../element";
import { bufferControl } from "./buffer-control";

test("leaves the delay alone inside a <moq-sync>, whose own delay applies instead", async () => {
	// The only DOM the component touches: elements that record their listeners and attributes.
	const listeners = new Map<string, (event: unknown) => void>();
	const element = () => {
		const attributes = new Map<string, string>();
		return {
			style: {},
			classList: { add: () => {}, remove: () => {} },
			setAttribute: (name: string, value: string) => attributes.set(name, value),
			removeAttribute: (name: string) => attributes.delete(name),
			getAttribute: (name: string) => attributes.get(name) ?? null,
			append: () => {},
			appendChild: () => {},
			addEventListener: (type: string, listener: (event: unknown) => void) => listeners.set(type, listener),
			removeEventListener: () => {},
		};
	};
	const original = {
		document: globalThis.document,
		frame: globalThis.requestAnimationFrame,
		cancel: globalThis.cancelAnimationFrame,
	};
	globalThis.document = {
		createElement: element,
		addEventListener: () => {},
		removeEventListener: () => {},
	} as unknown as Document;
	globalThis.requestAnimationFrame = () => 0;
	globalThis.cancelAnimationFrame = () => {};

	const group = new Signal<object | undefined>({});
	const outOfSync = new Signal(false);
	const delay = new Signal<unknown>("auto");
	const watch = {
		sync: { in: { sync: group }, out: { delay: new Signal(Duration.millis(300)), outOfSync } },
		get delay() {
			return delay.peek();
		},
		set delay(value) {
			delay.set(value);
		},
	} as unknown as MoqWatch;

	const effect = new Effect();
	try {
		bufferControl(effect, watch);
		await Promise.resolve();
		const press = () => listeners.get("keydown")?.({ key: "ArrowRight", preventDefault: () => {} });

		press();
		expect(delay.peek()).toBe("auto");

		// Out of step, the member plays alone at its own delay, which the control sets again.
		outOfSync.set(true);
		await Promise.resolve();
		press();
		expect(delay.peek()).toEqual(Duration.millis(310));
		outOfSync.set(false);
		delay.set("auto");

		// Out of the group, likewise.
		group.set(undefined);
		await Promise.resolve();
		press();
		expect(delay.peek()).toEqual(Duration.millis(310));
	} finally {
		effect.close();
		globalThis.document = original.document;
		globalThis.requestAnimationFrame = original.frame;
		globalThis.cancelAnimationFrame = original.cancel;
	}
});
