import type { Effect } from "@moq/signals";
import type { Indicators } from "../indicators.ts";

/** Shows when the player needs an update, or cannot decode the video or, lacking video, the audio. */
export function unsupportedIndicator(parent: Effect, indicators: Indicators): HTMLElement {
	const container = document.createElement("div");
	container.className = "watch-ui__notice watch-ui__unsupported-indicator";
	container.setAttribute("role", "status");
	container.setAttribute("aria-live", "polite");

	const text = document.createElement("span");
	text.className = "watch-ui__notice-text";
	container.appendChild(text);

	parent.run((effect) => {
		const value = effect.get(indicators)?.unsupported;
		container.style.display = value ? "" : "none";
		if (value) text.textContent = value;
	});

	return container;
}
