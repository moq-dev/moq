import type { Effect } from "@moq/signals";
import { icon, play } from "../icons.ts";
import { isPaused, type Watched } from "../status.ts";

/** A large centered play button shown while paused and playback can start. */
export function centerPlay(parent: Effect, watch: Watched & { paused: boolean }): HTMLElement {
	const button = document.createElement("button");
	button.type = "button";
	button.className = "center-play flex-center";
	button.title = "Play";
	button.setAttribute("aria-label", "Play");
	button.replaceChildren(icon(play));

	parent.run((effect) => {
		const state = effect.get(watch.out.state);
		const stuck = state.kind === "failed" || state.kind === "unsupported";
		button.style.display = isPaused(state) && !stuck ? "" : "none";
	});

	parent.event(button, "click", () => {
		watch.paused = false;
	});

	return button;
}
