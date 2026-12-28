import type { Effect } from "@moq/signals";
import { isWaiting, type Watched } from "../status.ts";

/** A spinner while playback waits on data. */
export function bufferingIndicator(parent: Effect, watch: Watched): HTMLElement {
	const container = document.createElement("div");
	container.className = "buffering";
	const spinner = document.createElement("div");
	spinner.className = "buffering-spinner";
	container.appendChild(spinner);

	parent.run((effect) => {
		container.style.display = isWaiting(effect.get(watch.out.state)) ? "" : "none";
	});

	return container;
}
