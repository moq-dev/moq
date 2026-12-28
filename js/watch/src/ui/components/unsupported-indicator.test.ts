import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import { waitFor } from "../../wait-for.test-util.ts";
import { fake, stubDocument } from "../dom.test-util.ts";
import { observeIndicators } from "../indicators.ts";
import { unsupportedIndicator } from "./unsupported-indicator.ts";

test("reports unsupported audio only when the broadcast has no video", async () => {
	using _document = stubDocument();

	const video = {
		catalog: new Signal<{ renditions: Record<string, { codec: string }> } | undefined>(undefined),
		error: new Signal<Error | undefined>(undefined),
		available: new Signal<Record<string, { codec: string }>>({}),
	};
	const audio = {
		catalog: new Signal({ renditions: { mic: { codec: "opus", enabled: false } } }),
		error: new Signal<Error | undefined>(undefined),
		available: new Signal<Record<string, { codec: string }>>({}),
	};
	const pending = new Signal(true);
	const watch = {
		out: {
			connection: new Signal({
				url: new Signal(undefined),
				status: new Signal("connected"),
				error: new Signal(undefined),
			}),
			broadcast: new Signal({ out: { status: new Signal("live"), error: new Signal(undefined) } }),
		},
		controls: { paused: new Signal(false) },
		video: {
			out: { error: new Signal(undefined) },
			source: { pending: new Signal(false), out: { ...video, config: new Signal(undefined) } },
		},
		audio: { in: { enabled: new Signal(false) }, blocked: new Signal(false), source: { pending, out: audio } },
	} as unknown as MoqWatch;

	const effect = new Effect();
	try {
		const container = fake(unsupportedIndicator(effect, observeIndicators(effect, watch)));
		const text = container.children[0];
		await waitFor(
			() => container.style.display === "none",
			(value) => value,
		);
		expect(container.style.display).toBe("none");

		// Disabled renditions release startup before WebCodecs answers.
		pending.set(false);
		await yieldNow();
		expect(container.style.display).toBe("none");

		audio.error.set(new DOMException("no supported audio renditions", "NotSupportedError"));
		await waitFor(
			() => text.textContent === "This audio codec is not supported by your browser: opus",
			(value) => value,
		);
		expect(container.style.display).toBe("");
		expect(text.textContent).toBe("This audio codec is not supported by your browser: opus");

		// A video section the reachability filter emptied is no video, so audio still reports.
		video.catalog.set({ renditions: {} });
		// An empty video catalog should leave the audio warning visible.
		await yieldNow();
		expect(container.style.display).toBe("");
		expect(text.textContent).toBe("This audio codec is not supported by your browser: opus");

		// Playable video carries the broadcast, so unsupported audio alone is not reported.
		const hd = { codec: "avc1.640028" };
		video.available.set({ hd });
		video.catalog.set({ renditions: { hd } });
		await waitFor(
			() => container.style.display === "none",
			(value) => value,
		);
		expect(container.style.display).toBe("none");

		video.available.set({});
		video.error.set(new DOMException("no supported video renditions", "NotSupportedError"));
		await waitFor(
			() => text.textContent === "This video codec is not supported by your browser: avc1.640028",
			(value) => value,
		);
		expect(container.style.display).toBe("");
		expect(text.textContent).toBe("This video codec is not supported by your browser: avc1.640028");
	} finally {
		effect.close();
	}
});
