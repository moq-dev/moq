import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import { hiddenIndicator } from "./hidden-indicator.ts";

test('explains each pause to viewers without visible="always" instructions', async () => {
	const container = { style: { display: "none" }, setAttribute() {}, appendChild() {} };
	const text = { textContent: "" };
	const page = Object.assign(new EventTarget(), {
		hidden: false,
		createElement: (tag: string) => (tag === "span" ? text : container),
	});
	const watch = {
		renderer: { out: { visible: new Signal(false) } },
		controls: { paused: new Signal(false), video: { visible: new Signal("20%") } },
		video: { source: { out: { catalog: new Signal({}), error: new Signal(undefined) } } },
		broadcast: { out: { status: new Signal("live") } },
	} as unknown as MoqWatch;

	const original = globalThis.document;
	const effect = new Effect();
	globalThis.document = page as unknown as Document;
	try {
		hiddenIndicator(effect, watch);
		await yieldNow();
		expect(container.style.display).toBe("");
		expect(text.textContent).toBe("Video paused while off-screen.");

		page.hidden = true;
		page.dispatchEvent(new Event("visibilitychange"));
		await yieldNow();
		expect(container.style.display).toBe("");
		expect(text.textContent).toBe("Video paused while the tab is hidden.");
	} finally {
		effect.close();
		globalThis.document = original;
	}
});
