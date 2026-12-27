import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import * as Catalog from "@moq/hang/catalog";
import { Effect, type Getter, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import type { Target } from "../../video/source.ts";
import { fakeDocument } from "./fake-dom.test-util.ts";

test("renditions of one size are told apart by name", async () => {
	const base = { codec: "avc1", container: { kind: "legacy" } } as const;
	const sized = (width: number, height: number) => ({
		...base,
		codedWidth: Catalog.u53(width),
		codedHeight: Catalog.u53(height),
	});
	const renditions = {
		low: sized(640, 360),
		main: sized(1920, 1080),
		backup: sized(1920, 1080),
		unsized: base,
		other: base,
	};
	const catalog: Getter<Catalog.Video | undefined> = new Signal({ renditions });
	const track: Getter<string | undefined> = new Signal(undefined);
	const watch = {
		video: { source: { out: { catalog, track } } },
		controls: { video: { target: new Signal<Target | undefined>(undefined) } },
	} as MoqWatch;

	const document = fakeDocument();
	using _document = stubGlobals({ document, HTMLElement: class {} });
	// `@moq/browser/ui` extends `HTMLElement` as it loads, so import under the stub.
	const { qualityTab } = await import("./quality.ts");
	const effect = new Effect();
	try {
		qualityTab(effect, watch);
		await yieldNow();
		expect(document.find("q-row-title").map((title) => title.text)).toEqual([
			"Auto",
			"1920×1080 · main",
			"1920×1080 · backup",
			"640×360",
			"unsized",
			"other",
		]);
	} finally {
		effect.close();
	}
});
