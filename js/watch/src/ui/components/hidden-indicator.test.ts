import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import { fake, stubDocument } from "../dom.test-util.ts";
import { hiddenIndicator } from "./hidden-indicator.ts";

test('explains each pause to viewers without visible="always" instructions', async () => {
	const failed = new Signal<Error | undefined>(undefined);
	const watch = {
		renderer: { out: { visible: new Signal(false) } },
		controls: { paused: new Signal(false), video: { visible: new Signal("20%") } },
		video: {
			out: { error: failed },
			source: { out: { catalog: new Signal({}), config: new Signal({}), error: new Signal(undefined) } },
		},
		out: { broadcast: new Signal({ out: { status: new Signal("live") } }) },
	} as unknown as MoqWatch;

	using page = stubDocument();
	const effect = new Effect();
	try {
		const container = fake(hiddenIndicator(effect, watch));
		await yieldNow();
		expect(container.shown("span")?.textContent).toBe("Video paused while off-screen.");

		page.hidden = true;
		page.dispatchEvent(new Event("visibilitychange"));
		await yieldNow();
		expect(container.shown("span")?.textContent).toBe("Video paused while the tab is hidden.");

		// The Retry notice takes its place.
		failed.set(new DOMException("invalid encoded video", "EncodingError"));
		await yieldNow();
		expect(container.shown("span")).toBeUndefined();
	} finally {
		effect.close();
	}
});
