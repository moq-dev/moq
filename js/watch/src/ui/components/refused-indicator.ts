import type { Effect } from "@moq/signals";
import type { Indicators } from "../indicators.ts";

/** Shows why the relay refused the connection, or the origin the broadcast, in place of the offline notice. */
export function refusedIndicator(parent: Effect, indicators: Indicators): HTMLElement {
	const container = document.createElement("div");
	container.className = "watch-ui__notice watch-ui__refused-indicator";
	container.setAttribute("role", "status");
	container.setAttribute("aria-live", "polite");

	const text = document.createElement("span");
	text.className = "watch-ui__notice-text";
	container.appendChild(text);

	parent.run((effect) => {
		const value = effect.get(indicators)?.refused;
		container.style.display = value ? "" : "none";
		if (value) text.textContent = value;
	});

	return container;
}
