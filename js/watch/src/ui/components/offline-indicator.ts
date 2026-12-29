import type { Effect } from "@moq/signals";
import type { Watched } from "../status.ts";

/** Says that the broadcast is not there, or that the player is off. */
export function offlineIndicator(parent: Effect, watch: Watched): HTMLElement {
	const container = document.createElement("div");
	container.className = "watch-ui__offline-indicator";
	container.setAttribute("role", "status");
	container.setAttribute("aria-live", "polite");

	const text = document.createElement("span");
	text.className = "watch-ui__offline-text";
	text.textContent = "OFFLINE";
	container.appendChild(text);

	parent.run((effect) => {
		const state = effect.get(watch.out.state);
		const offline = state.kind === "offline" || (state.kind === "idle" && state.reason === "disabled");
		container.style.display = offline ? "" : "none";
	});

	return container;
}
