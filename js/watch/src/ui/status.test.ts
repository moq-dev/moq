import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import { Effect, Signal } from "@moq/signals";
import type { PlayerState } from "../player.ts";
import { bufferingIndicator } from "./components/buffering-indicator.ts";
import { failedIndicator } from "./components/failed-indicator.ts";
import { hiddenIndicator } from "./components/hidden-indicator.ts";
import { offlineIndicator } from "./components/offline-indicator.ts";
import { refusedIndicator } from "./components/refused-indicator.ts";
import { tapForSound } from "./components/tap-for-sound.ts";
import { unsupportedIndicator } from "./components/unsupported-indicator.ts";
import { fake, stubDocument } from "./dom.test-util.ts";
import { badge } from "./status.ts";

const on = { live: true, audioBlocked: false } as const;
const message = "for a log";

// Everything the overlay shows for each state: the pill, and what holds the center.
const cases: [PlayerState, badge: string | undefined, ...center: string[]][] = [
	[{ kind: "idle", reason: "no-url", paused: false }, "No URL"],
	[{ kind: "idle", reason: "disabled", paused: false }, undefined, "OFFLINE"],
	[{ kind: "connecting", paused: false }, "Connecting"],
	[{ kind: "connecting", paused: true }, "Connecting", "play"],
	[{ kind: "connecting", paused: false, retry: { message } }, "Disconnected"],
	[{ kind: "offline", paused: false }, undefined, "OFFLINE"],
	[{ kind: "offline", paused: true }, undefined, "play", "OFFLINE"],
	[{ kind: "loading", paused: false }, "Loading", "spinner"],
	[{ kind: "loading", paused: true }, "Loading", "play"],
	[{ kind: "paused", live: true }, "Paused", "play"],
	[{ kind: "paused", live: false }, "Paused", "play"],
	[{ kind: "playing", ...on }, "Live"],
	[{ kind: "playing", ...on, live: false }, "DVR"],
	[{ kind: "buffering", ...on }, "Live", "spinner"],
	[{ kind: "buffering", ...on, live: false }, "DVR", "spinner"],
	[{ kind: "playing", ...on, audioBlocked: true }, "Live", "Tap for sound"],
	[{ kind: "buffering", ...on, audioBlocked: true }, "Live", "spinner", "Tap for sound"],
	[{ kind: "playing", ...on, videoHidden: "tab" }, "Live", "Video paused while the tab is hidden."],
	[{ kind: "playing", ...on, videoHidden: "offscreen" }, "Live", "Video paused while off-screen."],
	[
		{ kind: "unsupported", reason: "catalog", message, paused: true },
		undefined,
		"Update your player to watch this broadcast",
	],
	[
		{ kind: "unsupported", reason: "video", codecs: ["avc1.640028", "av01"], message, paused: true },
		undefined,
		"This video codec is not supported by your browser: avc1.640028, av01",
	],
	[
		{ kind: "unsupported", reason: "audio", codecs: [], message, paused: false },
		undefined,
		"This audio codec is not supported by your browser",
	],
	[{ kind: "failed", source: "connection", message, paused: true }, "Disconnected", "Could not connect", "Retry"],
	[
		{ kind: "failed", source: "broadcast", message: "unauthorized", paused: false },
		undefined,
		"This broadcast was refused: unauthorized",
	],
	[{ kind: "failed", source: "catalog", message, paused: false }, undefined, "Could not read this broadcast"],
	[{ kind: "failed", source: "video", message, paused: true }, undefined, "Could not play this video", "Retry"],
	[{ kind: "failed", source: "renderer", message, paused: false }, undefined, "Could not play this video"],
	[{ kind: "failed", source: "audio", message, paused: false }, undefined, "Could not play this audio"],
];

test("the overlay shows each state from `out.state` alone", async () => {
	using _document = stubDocument();
	using _element = stubGlobals({ HTMLElement: class {} });
	const { centerPlay } = await import("./components/center-play.ts");

	const state = new Signal<PlayerState>({ kind: "offline", paused: false });
	const retried: string[] = [];
	// The state and the actions are all it reaches.
	const watch = {
		out: { state, connection: new Signal({ retry: () => retried.push("connection") }) },
		video: { retry: () => retried.push("video") },
		audio: { out: { context: new Signal<AudioContext | undefined>(undefined) } },
		paused: true,
	};
	const effect = new Effect();
	try {
		const play = fake(centerPlay(effect, watch));
		const spinner = fake(bufferingIndicator(effect, watch));
		const offline = fake(offlineIndicator(effect, watch));
		const sound = fake(tapForSound(effect, watch));
		const notices = [refusedIndicator, unsupportedIndicator, failedIndicator, hiddenIndicator].map((create) =>
			fake(create(effect, watch)),
		);
		for (const [next, text, ...center] of cases) {
			state.set(next);
			await yieldNow();
			const shown = [
				...(play.style.display === "" ? ["play"] : []),
				...(spinner.style.display === "" ? ["spinner"] : []),
				...(offline.style.display === "" ? ["OFFLINE"] : []),
				...notices.flatMap((node) => ["span", "button"].flatMap((tag) => node.shown(tag)?.textContent ?? [])),
				...(sound.style.display === "" ? ["Tap for sound"] : []),
			];
			expect({ next, badge: badge(next)?.text, shown }).toEqual({ next, badge: text, shown: center });
			expect(badge(next)?.variant === "live").toBe(text === "Live");
			if (!center.includes("Retry")) continue;
			for (const node of notices) node.shown("button")?.dispatchEvent(new Event("click"));
		}
		expect(retried).toEqual(["connection", "video"]);
	} finally {
		effect.close();
	}
});
