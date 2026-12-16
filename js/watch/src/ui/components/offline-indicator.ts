import type { Effect } from "@moq/signals";
import type { Indicators } from "../indicators.ts";

export function offlineIndicator(parent: Effect, indicators: Indicators): HTMLElement {
	const container = document.createElement("div");
	container.className = "watch-ui__offline-indicator";
	container.setAttribute("role", "status");
	container.setAttribute("aria-live", "polite");

	const text = document.createElement("span");
	text.className = "watch-ui__offline-text";
	text.textContent = "OFFLINE";
	container.appendChild(text);

	parent.run((effect) => {
		const value = effect.get(indicators)?.offline;
		container.style.display = value ? "" : "none";
	});

	return container;
}
