import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import type * as Catalog from "@moq/hang/catalog";
import { Effect, type Getter, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import { fakeDocument } from "./fake-dom.test-util.ts";

const events: Catalog.TextConfig = {
	format: "vtt",
	role: "caption",
	container: { kind: "unknown", raw: { kind: "eventtimeline" } },
};
const loc: Catalog.TextConfig = { format: "vtt", role: "caption", container: { kind: "loc" } };

test("captions the player cannot render are never offered", async () => {
	const catalog = new Signal<Record<string, Catalog.TextConfig>>({ events });
	const available: Getter<Record<string, Catalog.TextConfig>> = catalog;
	const watch = {
		text: { out: { available } },
		controls: { text: { target: new Signal<string | undefined>(undefined) } },
		captions: undefined,
	} as MoqWatch;

	const document = fakeDocument();
	using _document = stubGlobals({ document, HTMLElement: class {} });
	// `@moq/browser/ui` extends `HTMLElement` as it loads, so import under the stub.
	const { captionsButton } = await import("./captions-button.ts");
	const { captionsTab } = await import("./captions.ts");
	const effect = new Effect();
	try {
		const button = captionsButton(effect, watch);
		captionsTab(effect, watch);
		// Every row the tab has listed, across redraws.
		const rows = () => document.find("q-row-title").map((title) => title.text);
		await yieldNow();
		// Alone it leaves no dead button.
		expect(button.style.display).toBe("none");
		expect(rows()).toEqual(["Off"]);
		expect(document.find("tab-empty")).toHaveLength(1);

		// Beside a rendition that renders, the button skips it.
		catalog.set({ events, loc });
		await yieldNow();
		expect(button.style.display).toBe("");
		expect(rows()).toEqual(["Off", "Off", "loc"]);
		button.dispatchEvent(new Event("click"));
		expect(watch.captions).toBe("loc");
	} finally {
		effect.close();
	}
});
