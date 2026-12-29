import { expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import { Effect, type Getter, Signal } from "@moq/signals";
import type { PlayerState } from "../../player.ts";
import type { Tab, UiState } from "../state.ts";
import { fakeDocument } from "./fake-dom.test-util.ts";

test("the badge calls the player's delay its buffer, not the total latency", async () => {
	const delay: Getter<Duration> = new Signal(Duration.millis(120));
	const watch = {
		sync: { out: { delay } },
		out: { state: new Signal<PlayerState>({ kind: "offline", paused: false }) },
	};
	const state: UiState = {
		chrome: new Signal(true),
		panel: new Signal(false),
		tab: new Signal<Tab>("quality"),
	};

	const document = fakeDocument();
	using _document = stubGlobals({ document, HTMLElement: class {} });
	// `@moq/browser/ui` extends `HTMLElement` as it loads, so import under the stub.
	const { liveBadge } = await import("./live-badge.ts");
	const effect = new Effect();
	try {
		liveBadge(effect, watch, state);
		await yieldNow();
		expect(document.find("badge-latency").map((label) => label.text)).toEqual(["+120 ms buffer"]);
	} finally {
		effect.close();
	}
});
