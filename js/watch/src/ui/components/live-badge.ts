import type { Effect } from "@moq/signals";
import { formatMillis } from "@moq/ui";
import type MoqWatch from "../../element.ts";
import type { UiState } from "../state.ts";

/**
 * Compact status pill. Shows a pulsing dot + LIVE when streaming, plus the
 * current buffer latency. Clicking jumps to the Latency tab.
 */
export function liveBadge(parent: Effect, watch: MoqWatch, state: UiState): HTMLElement {
	const button = document.createElement("button");
	button.type = "button";
	button.className = "badge flex-align-center";
	button.title = "Latency settings";

	const dot = document.createElement("span");
	dot.className = "badge-dot";
	const text = document.createElement("span");
	text.className = "badge-text";
	const latency = document.createElement("span");
	latency.className = "badge-latency";

	button.append(dot, text, latency);

	parent.run((effect) => {
		const badge = effect.get(state.indicators)?.badge;
		button.style.display = badge ? "" : "none";
		if (!badge) return;
		button.dataset.variant = badge.variant;
		text.textContent = badge.text.toUpperCase();
	});

	parent.run((effect) => {
		// Show the total added latency (jitter buffer + codec frame overhead),
		// which is what the viewer actually experiences.
		const total = effect.get(watch.sync.out.delay);
		latency.textContent = `+${formatMillis(total.asMillis())} latency`;
	});

	parent.event(button, "click", () => {
		state.tab.set("latency");
		state.panel.set(true);
	});

	return button;
}
