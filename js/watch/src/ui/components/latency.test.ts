import { expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import { Effect } from "@moq/signals";
import { delayControls, fakeDocument } from "./fake-dom.test-util.ts";

test("delay presets only change a member playing independently", async () => {
	const document = fakeDocument();
	using _globals = stubGlobals({
		document,
		HTMLElement: class {},
		requestAnimationFrame: () => 0,
		cancelAnimationFrame: () => {},
	});
	const { latencyTab } = await import("./latency.ts");
	const { watch, timeline } = delayControls({ max: Duration.secs(1) });
	const effect = new Effect();
	try {
		latencyTab(effect, watch);
		await yieldNow();
		const chips = document.find("chip");
		const [hint] = document.find("tab-hint");
		const [readout] = document.find("latency-stat-value");
		const press = () => chips[2].dispatchEvent(new Event("click"));
		expect(chips.every((chip) => chip.disabled)).toBe(true);
		expect(hint.text).toContain("its group, which sets the delay");
		expect(readout.textContent).toContain("(group)");
		press();
		expect(watch.delay).toEqual({ max: Duration.secs(1) });

		timeline.set({ kind: "apart" });
		await yieldNow();
		expect(chips.every((chip) => !chip.disabled)).toBe(true);
		expect(readout.textContent).toContain("(auto)");
		press();
		expect(watch.delay).toEqual(Duration.millis(250));
	} finally {
		effect.close();
	}
});
