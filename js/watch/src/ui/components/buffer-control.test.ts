import { expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import { bufferControl } from "./buffer-control.ts";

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
			getBoundingClientRect: () => ({ left: 0, width: 448 }),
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
		addEventListener: (type: string, listener: (event: unknown) => void) => listeners.set(type, listener),
		removeEventListener: () => {},
	} as unknown as Document;
	globalThis.requestAnimationFrame = () => 0;
	globalThis.cancelAnimationFrame = () => {};

	const timeline = new Signal<{ kind: string }>({ kind: "joined" });
	const delay = new Signal<unknown>("auto");
	const watch = {
		sync: { out: { timeline, delay: new Signal(Duration.millis(300)) } },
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
		await yieldNow();
		const press = () => listeners.get("keydown")?.({ key: "ArrowRight", preventDefault: () => {} });

		press();
		expect(delay.peek()).toBe("auto");

		// Once the group's delay no longer applies, as out of step, the member plays alone at its own
		// delay, which the control sets again.
		timeline.set({ kind: "none" });
		await yieldNow();
		press();
		expect(delay.peek()).toEqual(Duration.millis(310));
		timeline.set({ kind: "joined" });
		delay.set("auto");
		await yieldNow();
		// The group's delay applies again: the control sets nothing.
		press();
		expect(delay.peek()).toBe("auto");

		// Likewise once it lets go again, as when the group closes.
		timeline.set({ kind: "none" });
		await yieldNow();
		press();
		expect(delay.peek()).toEqual(Duration.millis(310));

		// A drag begun alone ends once the group's delay applies, and writes nothing after.
		const mouse = (type: string, clientX: number) => listeners.get(type)?.({ clientX });
		mouse("mousedown", 148);
		expect(delay.peek()).toEqual(Duration.millis(1000));
		timeline.set({ kind: "joined" });
		await yieldNow();
		mouse("mousemove", 248);
		timeline.set({ kind: "none" });
		await yieldNow();
		mouse("mousemove", 248);
		expect(delay.peek()).toEqual(Duration.millis(1000));
	} finally {
		effect.close();
		globalThis.document = original.document;
		globalThis.requestAnimationFrame = original.frame;
		globalThis.cancelAnimationFrame = original.cancel;
	}
});
