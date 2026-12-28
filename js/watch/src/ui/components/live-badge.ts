import { formatMillis } from "@moq/browser/ui";
import type { Duration } from "@moq/clock";
import type { Effect, Getter } from "@moq/signals";
import type { UiState } from "../state.ts";
import { badge, type Watched } from "../status.ts";

/**
 * Compact status pill. Shows a pulsing dot + LIVE while playing the live edge, plus the
 * player's buffer. Clicking jumps to the Latency tab.
 */
export function liveBadge(
	parent: Effect,
	watch: Watched & { sync: { out: { delay: Getter<Duration> } } },
	state: UiState,
): HTMLElement {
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
		const status = badge(effect.get(watch.out.state));
		button.style.display = status ? "" : "none";
		if (!status) return;
		button.dataset.variant = status.variant;
		text.textContent = status.text.toUpperCase();
	});

	parent.run((effect) => {
		// Only what the player holds back. Capture, encoding, and the network add latency it can't see.
		const delay = effect.get(watch.sync.out.delay);
		latency.textContent = `+${formatMillis(delay.asMillis())} buffer`;
	});

	parent.event(button, "click", () => {
		state.tab.set("latency");
		state.panel.set(true);
	});

	return button;
}
