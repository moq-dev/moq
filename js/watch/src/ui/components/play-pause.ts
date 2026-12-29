import { controlButton } from "@moq/browser/ui";
import type { Effect, Getter } from "@moq/signals";
import { icon, pause, play } from "../icons.ts";

/** Play/pause control bound to the paused state. */
export function playPauseButton(
	parent: Effect,
	watch: { paused: boolean; controls: { paused: Getter<boolean> } },
): HTMLElement {
	const button = controlButton(play, "Play");

	parent.run((effect) => {
		const paused = effect.get(watch.controls.paused);
		button.title = paused ? "Play" : "Pause";
		button.setAttribute("aria-label", button.title);
		button.replaceChildren(icon(paused ? play : pause));
	});

	parent.event(button, "click", () => {
		watch.paused = !watch.paused;
	});

	return button;
}
