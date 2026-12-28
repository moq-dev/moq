import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import { Effect, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import { fakeDocument } from "./fake-dom.test-util.ts";

test("speed chips set the DVR speed", async () => {
	const document = fakeDocument();
	using _globals = stubGlobals({ document, HTMLElement: class {} });
	const { speedTab } = await import("./speed.ts");
	const speed = new Signal(1);
	const effect = new Effect();
	try {
		speedTab(effect, { controls: { speed } } as MoqWatch);
		await yieldNow();
		const chips = document.find("chip");
		expect(chips.map((chip) => chip.text)).toEqual(["0.5x", "1x", "2x", "4x", "8x", "16x"]);
		chips[4].dispatchEvent(new Event("click"));
		expect(speed.peek()).toBe(8);
		chips[1].dispatchEvent(new Event("click"));
		expect(speed.peek()).toBe(1);
	} finally {
		effect.close();
	}
});
