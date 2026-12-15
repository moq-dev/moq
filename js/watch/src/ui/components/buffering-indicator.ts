import type { Effect } from "@moq/signals";
import type { Indicators } from "../indicators.ts";

export function bufferingIndicator(parent: Effect, indicators: Indicators): HTMLElement {
	const container = document.createElement("div");
	container.className = "buffering";
	const spinner = document.createElement("div");
	spinner.className = "buffering-spinner";
	container.appendChild(spinner);

	parent.run((effect) => {
		const value = effect.get(indicators)?.buffering;
		container.style.display = value ? "" : "none";
	});

	return container;
}
